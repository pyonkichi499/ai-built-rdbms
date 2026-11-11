//! 参照整合性の action: CASCADE / SET NULL / SET DEFAULT（`m5/07` §5.6・§6.5）。
//!
//! 子の行は先にすべて集めてから書く。書き込みは `executor/dml.rs` の共有関数を通すので、NOT NULL・CHECK・
//! 索引・さらに先の FK のイベントも通常の DML と同じ経路になる。

use std::sync::Arc;

use super::check::{SnapKind, child_rows_matching, ri_snapshot};
use super::keys::RiKeyCmp;
use super::queue::RiOp;
use super::rel::{FkPlan, PlanFor, plan};
use crate::catalog::builtin::find_cast;
use crate::catalog::fk::{FkAction, ForeignKeyDef};
use crate::error::{Error, Result, sqlstate};
use crate::executor::ExecCtx;
use crate::executor::dml::{delete_row, update_with_indexes};
use crate::executor::eval::{apply_cast, eval_const};
use crate::executor::nodes::lock_rows::serialize_failure;
use crate::storage::TmResult;
use crate::types::{Datum, Row, SqlType, TypeEnv};

/// 子の行をどう書き換えるか。
enum Change<'a> {
    Delete,
    /// 親の新しいキーを子の列に写す（ON UPDATE CASCADE）。
    Assign(&'a [Datum]),
    /// 対象の列を NULL にする。
    Null(&'a [i16]),
    /// 対象の列を DEFAULT にする。
    Default(&'a [i16]),
}

/// ON DELETE / ON UPDATE CASCADE。`new_key` は UPDATE のときの新しい親のキー。
pub fn cascade(
    ctx: &mut ExecCtx<'_>,
    fk: &Arc<ForeignKeyDef>,
    op: RiOp,
    old_key: &[Datum],
    new_key: Option<&[Datum]>,
) -> Result<()> {
    let plan = plan(ctx, fk, PlanFor::Action)?;
    match (op, new_key) {
        (RiOp::Delete, _) => write_children(ctx, &plan, old_key, &Change::Delete),
        (RiOp::Update, Some(nk)) => write_children(ctx, &plan, old_key, &Change::Assign(nk)),
        (RiOp::Update, None) => Err(Error::internal("ON UPDATE CASCADE without a new key")),
    }
}

/// ON DELETE / ON UPDATE SET NULL / SET DEFAULT。
pub fn set_null_or_default(
    ctx: &mut ExecCtx<'_>,
    fk: &Arc<ForeignKeyDef>,
    op: RiOp,
    old_key: &[Datum],
    kind: FkAction,
) -> Result<()> {
    let plan = plan(ctx, fk, PlanFor::Action)?;
    // `ON DELETE SET ... (cols)` の列。ON UPDATE と列の指定がないときは FK の全列。
    let cols: &[i16] = if op == RiOp::Delete && !fk.set_cols.is_empty() {
        &fk.set_cols
    } else {
        &fk.child_cols
    };
    let change = match kind {
        FkAction::SetNull => Change::Null(cols),
        FkAction::SetDefault => Change::Default(cols),
        other => {
            return Err(Error::internal(format!(
                "set_null_or_default called for {other:?}"
            )));
        }
    };
    write_children(ctx, &plan, old_key, &change)
}

fn col_index(plan: &FkPlan, attnum: i16) -> Result<usize> {
    plan.child
        .def
        .columns
        .iter()
        .position(|c| c.attnum == attnum)
        .ok_or_else(|| Error::internal("foreign key column does not exist"))
}

fn child_col_type(plan: &FkPlan, i: usize) -> Result<SqlType> {
    let attnum = *plan
        .fk
        .child_cols
        .get(i)
        .ok_or_else(|| Error::internal("foreign key column out of range"))?;
    Ok(plan.child.def.columns[col_index(plan, attnum)?].ty)
}

/// 親の値を子の列の型へ直す（代入キャスト）。
fn to_child_value(d: &Datum, cmp: RiKeyCmp, child_ty: SqlType, env: &TypeEnv<'_>) -> Result<Datum> {
    if d.is_null() {
        return Ok(Datum::Null);
    }
    match cmp {
        RiKeyCmp::Same => Ok(d.clone()),
        RiKeyCmp::IntCross => int_to(d, child_ty),
        RiKeyCmp::CastChild { from, to } => {
            let cast = find_cast(to.oid, from.oid).ok_or_else(|| {
                Error::internal("no cast from the referenced column type to the referencing one")
            })?;
            apply_cast(d.clone(), to, from, cast.method, env)
        }
    }
}

fn int_to(d: &Datum, ty: SqlType) -> Result<Datum> {
    use crate::types::oid;
    let v: i64 = match d {
        Datum::Int2(x) => i64::from(*x),
        Datum::Int4(x) => i64::from(*x),
        Datum::Int8(x) => *x,
        other => return Ok(other.clone()),
    };
    let out_of_range = |what: &str| {
        Error::new(
            sqlstate::NUMERIC_VALUE_OUT_OF_RANGE,
            format!("{what} out of range"),
        )
    };
    match ty.oid {
        oid::INT2 => i16::try_from(v)
            .map(Datum::Int2)
            .map_err(|_| out_of_range("smallint")),
        oid::INT4 => i32::try_from(v)
            .map(Datum::Int4)
            .map_err(|_| out_of_range("integer")),
        _ => Ok(Datum::Int8(v)),
    }
}

/// `row` に `change` を適用した新しい行。
fn changed_row(ctx: &ExecCtx<'_>, plan: &FkPlan, row: &Row, change: &Change<'_>) -> Result<Row> {
    let mut new = row.clone();
    match change {
        Change::Delete => {}
        Change::Assign(new_key) => {
            for (i, attnum) in plan.fk.child_cols.iter().enumerate() {
                let idx = col_index(plan, *attnum)?;
                let v = new_key
                    .get(i)
                    .ok_or_else(|| Error::internal("new key is shorter than the foreign key"))?;
                new[idx] = to_child_value(v, plan.cmp[i], child_col_type(plan, i)?, ctx.type_env)?;
            }
        }
        Change::Null(cols) => {
            for attnum in *cols {
                new[col_index(plan, *attnum)?] = Datum::Null;
            }
        }
        Change::Default(cols) => {
            let empty = Row::new();
            let ec = ctx.eval_ctx();
            for attnum in *cols {
                let idx = col_index(plan, *attnum)?;
                new[idx] = match plan.child.defaults.get(idx).and_then(Option::as_ref) {
                    Some(e) => eval_const(e, &empty, &ec)?,
                    None => Datum::Null,
                };
            }
        }
    }
    Ok(new)
}

/// `old_key` を参照する子の行をすべて `change` で書き換える。Read Committed で並行更新に当たったら、
/// 新しいスナップショットで走査をやり直す。
fn write_children(
    ctx: &mut ExecCtx<'_>,
    plan: &Arc<FkPlan>,
    old_key: &[Datum],
    change: &Change<'_>,
) -> Result<()> {
    let rr = ctx.xact_snapshot.is_some();
    loop {
        ctx.check_interrupts()?;
        let snap = ri_snapshot(ctx, SnapKind::Latest);
        let rows = child_rows_matching(ctx, plan, old_key, &snap)?;
        if rows.is_empty() {
            return Ok(());
        }
        // Repeatable Read は、トランザクションのスナップショットで見えない版を書こうとしたら 40001。
        let cross = ctx.xact_snapshot.cloned();
        let w = ctx.write_ctx()?;
        let mut conflict = false;
        for t in rows {
            ctx.check_interrupts()?;
            let result = if matches!(change, Change::Delete) {
                delete_row(
                    ctx,
                    &plan.child.rel,
                    &w,
                    &snap,
                    t.tid,
                    &t.row,
                    cross.as_ref(),
                )?
            } else {
                let new = changed_row(ctx, plan, &t.row, change)?;
                if let Some(checker) = &plan.child.checker {
                    checker.check(ctx, &new)?;
                }
                update_with_indexes(
                    ctx,
                    &plan.child.rel,
                    &w,
                    &snap,
                    t.tid,
                    &t.row,
                    &new,
                    cross.as_ref(),
                )?
                .result
            };
            match result {
                TmResult::Ok | TmResult::SelfModified { .. } => {}
                TmResult::Deleted { .. } => {
                    if rr {
                        return Err(serialize_failure("delete"));
                    }
                }
                TmResult::Updated { .. } if rr => return Err(serialize_failure("update")),
                TmResult::Updated { .. } => conflict = true,
                other => {
                    return Err(Error::internal(format!(
                        "unexpected result of a foreign key action on table \"{}\": {other:?}",
                        plan.child.def.name
                    )));
                }
            }
        }
        // 親を消したり変えたりしうるのは action だけなので、確認済みのキャッシュを捨てる。
        ctx.ri.clear_verified();
        ctx.txn.command_counter_increment()?;
        if !conflict {
            return Ok(());
        }
    }
}
