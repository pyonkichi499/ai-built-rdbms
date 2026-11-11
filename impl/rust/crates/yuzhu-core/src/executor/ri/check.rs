//! 参照整合性の検査（`m5/07` §5.4・§5.5・§6.4）。
//!
//! - `check_parent`: 子の行に親があるか（PG の `RI_FKey_check`）。
//! - `parent_key_gone`: 親のキーが無くなったとき子が残っていないか（NO ACTION と RESTRICT。`ri_restrict`）。
//!
//! 検索は索引（なければ全件走査）で候補を集めてから、1 件ずつ `FOR KEY SHARE` でロックする。

use std::ops::Deref;
use std::sync::Arc;

use super::keys::{
    NullClass, RiKeyCmp, cast_implicit, child_key_to_parent, extract_key, null_class, permute_key,
};
use super::rel::{FkPlan, PlanFor, plan};
use crate::catalog::TableDef;
use crate::catalog::fk::{FkMatch, ForeignKeyDef};
use crate::error::{Error, Result, sqlstate};
use crate::executor::ExecCtx;
use crate::executor::nodes::lock_rows::serialize_failure;
use crate::storage::{HeapTuple, ResolvedScanKeys, RowWait, ScanDirection, TmResult};
use crate::txn::{LockTupleMode, RegisteredSnapshot, Snapshot};
use crate::types::{Datum, Row, Tid, TypeEnv, cmp_datum, io};

/// RI の検索が使うスナップショット。
#[derive(Debug)]
pub enum RiSnapshot {
    /// 検査ごとに取り直した最新のスナップショット（登録つき）。
    Latest(RegisteredSnapshot),
    /// 登録のない写し（Repeatable Read のトランザクションのスナップショット、または単体テスト用の代用）。
    Plain(Snapshot),
}

impl Deref for RiSnapshot {
    type Target = Snapshot;
    fn deref(&self) -> &Snapshot {
        match self {
            RiSnapshot::Latest(r) => r,
            RiSnapshot::Plain(s) => s,
        }
    }
}

/// どのスナップショットで検索するか（FK-D5）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SnapKind {
    /// PG の `detectNewRows = false`。Repeatable Read ではトランザクションのスナップショット。
    Check,
    /// PG の `detectNewRows = true`。常に最新。
    Latest,
}

/// 検索に使うスナップショットを作る。自分のここまでの変更（CCI の後）が見える。
pub fn ri_snapshot(ctx: &ExecCtx<'_>, kind: SnapKind) -> RiSnapshot {
    let cid = ctx.txn.cid;
    let own = ctx.txn.xid;
    if let (Some(x), SnapKind::Check) = (ctx.xact_snapshot, kind) {
        let mut s = x.clone();
        s.curcid = cid;
        s.own_xid = own;
        return RiSnapshot::Plain(s);
    }
    if let Some(r) = ctx.runtime.latest_snapshot(own, cid) {
        return RiSnapshot::Latest(r);
    }
    let mut s = ctx.snapshot.clone();
    s.curcid = cid;
    s.own_xid = own;
    RiSnapshot::Plain(s)
}

// ----- エラー ---------------------------------------------------------------------------

fn col_names(def: &TableDef, attnums: &[i16]) -> Vec<String> {
    attnums
        .iter()
        .map(|a| {
            def.columns
                .iter()
                .find(|c| c.attnum == *a)
                .map_or_else(|| "?".to_owned(), |c| c.name.clone())
        })
        .collect()
}

fn key_text(def: &TableDef, attnums: &[i16], key: &[Datum], env: &TypeEnv<'_>) -> String {
    attnums
        .iter()
        .zip(key)
        .map(|(a, d)| {
            def.columns
                .iter()
                .find(|c| c.attnum == *a)
                .and_then(|c| io::output_text_env(d, c.ty, env))
                .unwrap_or_else(|| "null".to_owned())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// 23503。子の検査が親を見つけられなかった。
pub fn child_violation(
    fk: &ForeignKeyDef,
    child: &TableDef,
    parent: &TableDef,
    key: &[Datum],
    env: &TypeEnv<'_>,
) -> Error {
    Error::new(
        sqlstate::FOREIGN_KEY_VIOLATION,
        format!(
            "insert or update on table \"{}\" violates foreign key constraint \"{}\"",
            child.name, fk.name
        ),
    )
    .with_detail(format!(
        "Key ({})=({}) is not present in table \"{}\".",
        col_names(child, &fk.child_cols).join(", "),
        key_text(child, &fk.child_cols, key, env),
        parent.name
    ))
    .with_table(child.schema.clone(), child.name.clone())
    .with_constraint(fk.name.clone())
}

/// 23503。MATCH FULL で NULL と非 NULL が混ざっていた。
pub fn match_full_violation(fk: &ForeignKeyDef, child: &TableDef) -> Error {
    Error::new(
        sqlstate::FOREIGN_KEY_VIOLATION,
        format!(
            "insert or update on table \"{}\" violates foreign key constraint \"{}\"",
            child.name, fk.name
        ),
    )
    .with_detail("MATCH FULL does not allow mixing of null and nonnull key values.")
    .with_table(child.schema.clone(), child.name.clone())
    .with_constraint(fk.name.clone())
}

/// 23503。親のキーを消したのに子が残っている。
pub fn parent_violation(
    fk: &ForeignKeyDef,
    child: &TableDef,
    parent: &TableDef,
    old_key: &[Datum],
    env: &TypeEnv<'_>,
) -> Error {
    Error::new(
        sqlstate::FOREIGN_KEY_VIOLATION,
        format!(
            "update or delete on table \"{}\" violates foreign key constraint \"{}\" on table \"{}\"",
            parent.name, fk.name, child.name
        ),
    )
    .with_detail(format!(
        "Key ({})=({}) is still referenced from table \"{}\".",
        col_names(parent, &fk.parent_cols).join(", "),
        key_text(parent, &fk.parent_cols, old_key, env),
        child.name
    ))
    .with_table(child.schema.clone(), child.name.clone())
    .with_constraint(fk.name.clone())
}

// ----- ロック付きの検索 ------------------------------------------------------------------

enum Locked {
    Gone,
    Match,
}

/// `tid` の行を `KeyShare` でロックし、最新版が `recheck` を満たせば返す。
fn lock_candidate(
    ctx: &mut ExecCtx<'_>,
    rel: &crate::storage::RelHandle,
    tid: Tid,
    snap: &Snapshot,
    recheck: &dyn Fn(&ExecCtx<'_>, &Row) -> Result<bool>,
) -> Result<Locked> {
    let Some(fetched) = ctx.storage.fetch(rel, snap, tid)? else {
        return Ok(Locked::Gone);
    };
    if !recheck(ctx, &fetched.row)? {
        return Ok(Locked::Gone);
    }
    let w = ctx.write_ctx()?;
    let wait = ctx
        .wait
        .ok_or_else(|| Error::internal("foreign key checks need a wait context"))?;
    let rr = ctx.xact_snapshot.is_some();
    let out = ctx.storage.lock_tuple(
        rel,
        &w,
        snap,
        tid,
        LockTupleMode::KeyShare,
        RowWait::Block,
        !rr,
        &wait,
    )?;
    match out.result {
        TmResult::Ok => {
            let t = out.latest.unwrap_or(fetched);
            if recheck(ctx, &t.row)? {
                Ok(Locked::Match)
            } else {
                Ok(Locked::Gone)
            }
        }
        TmResult::Deleted { .. } | TmResult::Updated { .. } if rr => {
            Err(serialize_failure("update"))
        }
        TmResult::Deleted { .. } | TmResult::Invisible | TmResult::SelfModified { .. } => {
            Ok(Locked::Gone)
        }
        other => Err(Error::internal(format!(
            "unexpected result of locking a row for a foreign key check: {other:?}"
        ))),
    }
}

/// 索引を `probe`（索引の列順）で引き、候補の TID を集める。
fn index_tids(
    ctx: &ExecCtx<'_>,
    index: &crate::storage::IndexHandle,
    probe: Vec<Datum>,
) -> Result<Vec<Tid>> {
    let keys = ResolvedScanKeys {
        eq: probe.into_iter().map(Some).collect(),
        ..ResolvedScanKeys::default()
    };
    let mut scan = ctx
        .indexes
        .begin_scan(index, &keys, ScanDirection::Forward)?;
    let mut tids = Vec::new();
    while let Some(t) = ctx.indexes.scan_next(&mut scan)? {
        ctx.check_interrupts()?;
        tids.push(t);
    }
    Ok(tids)
}

/// 親の行（キー `probe` = 子のキーを親の型へ直し、親の索引の列順に並べたもの）を探してロックする。
fn find_parent_and_lock(
    ctx: &mut ExecCtx<'_>,
    plan: &FkPlan,
    probe: &[Datum],
    snap: &Snapshot,
) -> Result<bool> {
    let tids = index_tids(ctx, &plan.parent_index, probe.to_vec())?;
    let want = probe.to_vec();
    let perm = plan.parent_perm.clone();
    let parent_cols = plan.fk.parent_cols.clone();
    let recheck = move |_: &ExecCtx<'_>, row: &Row| -> Result<bool> {
        let key = extract_key(row, &parent_cols);
        let ordered = permute_key_by_index(&key, &perm);
        Ok(ordered.len() == want.len()
            && ordered
                .iter()
                .zip(&want)
                .all(|(a, b)| cmp_datum(a, b) == std::cmp::Ordering::Equal))
    };
    for tid in tids {
        ctx.check_interrupts()?;
        if let Locked::Match = lock_candidate(ctx, &plan.parent.rel, tid, snap, &recheck)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// FK の列順のキーを、索引の列順（`perm[i]` = 索引の i 番目に入る FK のキーの位置）に並べ直す。
fn permute_key_by_index(key: &[Datum], perm: &[usize]) -> Vec<Datum> {
    permute_key(key, perm)
}

/// 子の行のキーが、親のキー `parent_key`（親の型）と等しいか。
fn child_row_matches(
    plan: &FkPlan,
    row: &Row,
    parent_key: &[Datum],
    env: &TypeEnv<'_>,
) -> Result<bool> {
    let key = extract_key(row, &plan.fk.child_cols);
    if null_class(&key) != NullClass::NoneNull {
        return Ok(false);
    }
    let converted = child_key_to_parent(&key, &plan.cmp, env)?;
    Ok(converted
        .iter()
        .zip(parent_key)
        .all(|(a, b)| cmp_datum(a, b) == std::cmp::Ordering::Equal))
}

/// 親のキー `old_key`（親の列順・親の型）を参照している子の行を集める（まだロックしない）。
pub fn child_rows_matching(
    ctx: &ExecCtx<'_>,
    plan: &FkPlan,
    old_key: &[Datum],
    snap: &Snapshot,
) -> Result<Vec<HeapTuple>> {
    let mut out = Vec::new();
    if let Some((index, perm)) = &plan.child_index {
        let probe = permute_key(old_key, perm);
        for tid in index_tids(ctx, index, probe)? {
            if let Some(t) = ctx.storage.fetch(&plan.child.rel, snap, tid)?
                && child_row_matches(plan, &t.row, old_key, ctx.type_env)?
            {
                out.push(t);
            }
        }
        return Ok(out);
    }
    let mut scan = ctx.storage.begin_scan(&plan.child.rel, snap)?;
    while let Some(t) = ctx.storage.scan_next(&mut scan)? {
        ctx.check_interrupts()?;
        if child_row_matches(plan, &t.row, old_key, ctx.type_env)? {
            out.push(t);
        }
    }
    Ok(out)
}

/// 子の行のうち、ロックした最新版でも `old_key` を参照しているものがあるか。
fn child_row_referencing(
    ctx: &mut ExecCtx<'_>,
    plan: &Arc<FkPlan>,
    old_key: &[Datum],
    snap: &Snapshot,
) -> Result<bool> {
    let candidates = child_rows_matching(ctx, plan, old_key, snap)?;
    for t in candidates {
        ctx.check_interrupts()?;
        let p = Arc::clone(plan);
        let key = old_key.to_vec();
        let recheck =
            move |c: &ExecCtx<'_>, row: &Row| child_row_matches(&p, row, &key, c.type_env);
        if let Locked::Match = lock_candidate(ctx, &plan.child.rel, t.tid, snap, &recheck)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 同じキーの親の行が（この文の変更の後に）あるか。見つけた行は `KeyShare` でロックする。
fn parent_key_exists(
    ctx: &mut ExecCtx<'_>,
    plan: &Arc<FkPlan>,
    old_key: &[Datum],
    snap: &Snapshot,
) -> Result<bool> {
    let probe = permute_key(old_key, &plan.parent_perm);
    find_parent_and_lock(ctx, plan, &probe, snap)
}

// ----- イベントの処理 ---------------------------------------------------------------------

/// 子の検査（`CheckParent`。§5.4）。
pub fn check_parent(
    ctx: &mut ExecCtx<'_>,
    fk: &Arc<ForeignKeyDef>,
    child_tid: Tid,
    key: &[Datum],
) -> Result<()> {
    let plan = plan(ctx, fk, PlanFor::CheckParent)?;
    let snap = ri_snapshot(ctx, SnapKind::Check);
    // 1. 子の版がまだ生きているか。
    if ctx
        .storage
        .fetch(&plan.child.rel, &snap, child_tid)?
        .is_none()
    {
        return Ok(());
    }
    // 2. NULL。
    match (fk.match_type, null_class(key)) {
        (_, NullClass::AllNull) | (FkMatch::Simple, NullClass::Mixed) => return Ok(()),
        (FkMatch::Full, NullClass::Mixed) => return Err(match_full_violation(fk, &plan.child.def)),
        (_, NullClass::NoneNull) => {}
    }
    // 3. 確認済み。
    if ctx.ri.is_verified(fk.oid, key) {
        return Ok(());
    }
    // 4. 親を引く。
    let converted = child_key_to_parent(key, &plan.cmp, ctx.type_env)?;
    let probe = permute_key(&converted, &plan.parent_perm);
    if find_parent_and_lock(ctx, &plan, &probe, &snap)? {
        ctx.ri.mark_verified(fk.oid, key.to_vec());
        Ok(())
    } else {
        Err(child_violation(
            fk,
            &plan.child.def,
            &plan.parent.def,
            key,
            ctx.type_env,
        ))
    }
}

/// 親側の検査（NO ACTION と RESTRICT。§5.5）。
pub fn parent_key_gone(
    ctx: &mut ExecCtx<'_>,
    fk: &Arc<ForeignKeyDef>,
    old_key: &[Datum],
    is_no_action: bool,
) -> Result<()> {
    let plan = plan(ctx, fk, PlanFor::ParentGone)?;
    if null_class(old_key) != NullClass::NoneNull {
        return Ok(());
    }
    let snap = ri_snapshot(ctx, SnapKind::Latest);
    if is_no_action && parent_key_exists(ctx, &plan, old_key, &snap)? {
        return Ok(());
    }
    if child_row_referencing(ctx, &plan, old_key, &snap)? {
        Err(parent_violation(
            fk,
            &plan.child.def,
            &plan.parent.def,
            old_key,
            ctx.type_env,
        ))
    } else {
        Ok(())
    }
}

/// 子のキー（子の型）を親の型へ直した値が等しいか（初期検査などが使う）。
pub fn cast_child_value(d: &Datum, cmp: RiKeyCmp, env: &TypeEnv<'_>) -> Result<Datum> {
    match cmp {
        RiKeyCmp::Same | RiKeyCmp::IntCross => Ok(d.clone()),
        RiKeyCmp::CastChild { from, to } => cast_implicit(d, from, to, env),
    }
}
