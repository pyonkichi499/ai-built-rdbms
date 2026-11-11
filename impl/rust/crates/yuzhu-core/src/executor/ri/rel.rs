//! RI が文の途中で開く関係と、制約ごとの検索の計画（`m5/07` §4.4・§6.3）。
//!
//! 相手の表は `ctx.catalog` から引く（文の最初のカタログ用スナップショット）。開く前にリレーションロックを
//! 取る（`RuntimeInfo::lock_relation`。§5.9）。

use std::sync::Arc;

use super::keys::{RiKeyCmp, classify_pair};
use crate::catalog::TableDef;
use crate::catalog::fk::ForeignKeyDef;
use crate::error::{Error, Result};
use crate::executor::ExecCtx;
use crate::executor::dml::RowChecker;
use crate::planner::physical::{PhysCheck, PhysExpr};
use crate::storage::{IndexHandle, RelHandle};
use crate::txn::lock::LockMode;
use crate::types::Oid;

/// RI が開いた表。
#[derive(Debug)]
pub struct RiRel {
    pub def: Arc<TableDef>,
    pub rel: RelHandle,
    /// 書き込む相手（CASCADE / SET NULL / SET DEFAULT の子）のときだけ `Some`。NOT NULL と CHECK の検査。
    pub checker: Option<RowChecker>,
    /// 列ごとの DEFAULT（式を持たない列は `None`）。書き込む相手のときだけ入る。
    pub defaults: Vec<Option<PhysExpr>>,
}

impl RiRel {
    /// 表 `oid` を開く。`for_write` なら NOT NULL / CHECK / DEFAULT の実行用の式も作る。
    pub fn open(ctx: &ExecCtx<'_>, oid: Oid, for_write: bool) -> Result<RiRel> {
        let def = ctx.catalog.table_by_oid(oid)?.ok_or_else(|| {
            Error::internal(format!(
                "relation with OID {oid} referenced by a foreign key does not exist"
            ))
        })?;
        let rel = RelHandle::from_table(&def);
        if !for_write {
            return Ok(RiRel {
                def,
                rel,
                checker: None,
                defaults: Vec::new(),
            });
        }
        let checks = crate::analyzer::analyze_table_checks_bound(ctx.catalog, &def)?
            .iter()
            .map(|c| {
                Ok(PhysCheck {
                    name: c.name.clone(),
                    expr: crate::expr::walk::lower_single_rel(&c.expr)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let not_null = def.columns.iter().map(|c| c.not_null).collect();
        let defaults = def
            .columns
            .iter()
            .map(|c| {
                crate::analyzer::analyze_column_default_in_table(ctx.catalog, &def, c)?
                    .map(|e| crate::expr::walk::lower_single_rel(&e))
                    .transpose()
            })
            .collect::<Result<Vec<_>>>()?;
        let checker = RowChecker::new(def.oid, def.name.clone(), not_null, checks);
        Ok(RiRel {
            def,
            rel,
            checker: Some(checker),
            defaults,
        })
    }
}

/// 制約ごとの検索の計画。初めて使うときに作ってキューに覚える。
#[derive(Debug)]
pub struct FkPlan {
    pub fk: Arc<ForeignKeyDef>,
    pub child: Arc<RiRel>,
    pub parent: Arc<RiRel>,
    /// 列の組ごと。
    pub cmp: Vec<RiKeyCmp>,
    pub parent_index: IndexHandle,
    /// 親の索引の列位置 i に入れるプローブは、FK のキーの何番目か。
    pub parent_perm: Vec<usize>,
    /// 子で使える索引（FK-D12）とその並べ替え。`None` なら全件走査。
    pub child_index: Option<(IndexHandle, Vec<usize>)>,
}

/// 何のために計画を使うか（取るリレーションロックを決める。§5.9）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PlanFor {
    /// 子の検査: 親に `RowShare`。
    CheckParent,
    /// 親側の検査: 子に `RowShare`。
    ParentGone,
    /// CASCADE / SET NULL / SET DEFAULT: 子に `RowExclusive`。
    Action,
}

/// `fk` の計画を返す（なければ作ってキューに覚える）。作る前にロックを取る（FK-D17）。
pub fn plan(
    ctx: &mut ExecCtx<'_>,
    fk: &Arc<ForeignKeyDef>,
    purpose: PlanFor,
) -> Result<Arc<FkPlan>> {
    let (oid, mode) = match purpose {
        PlanFor::CheckParent => (fk.parent, LockMode::RowShare),
        PlanFor::ParentGone => (fk.child, LockMode::RowShare),
        PlanFor::Action => (fk.child, LockMode::RowExclusive),
    };
    if ctx.ri.mark_locked(oid, mode) {
        ctx.runtime.lock_relation(oid, mode)?;
    }
    if let Some(p) = ctx.ri.plan_cached(fk.oid) {
        return Ok(Arc::clone(p));
    }
    let writes = fk.on_delete.writes_child() || fk.on_update.writes_child();
    let child = open_cached(ctx, fk.child, writes)?;
    let parent = if fk.parent == fk.child {
        Arc::clone(&child)
    } else {
        open_cached(ctx, fk.parent, false)?
    };
    let col_ty = |t: &TableDef, attnum: i16| {
        t.columns
            .iter()
            .find(|c| c.attnum == attnum)
            .map(|c| c.ty)
            .ok_or_else(|| Error::internal("foreign key column does not exist"))
    };
    let mut cmp = Vec::with_capacity(fk.child_cols.len());
    for (c, p) in fk.child_cols.iter().zip(&fk.parent_cols) {
        let (ct, pt) = (col_ty(&child.def, *c)?, col_ty(&parent.def, *p)?);
        cmp.push(
            classify_pair(ct, pt)
                .ok_or_else(|| Error::internal("foreign key columns have incompatible types"))?,
        );
    }
    let parent_index = parent
        .rel
        .indexes
        .iter()
        .find(|i| i.oid == fk.parent_index)
        .cloned()
        .ok_or_else(|| Error::internal("the unique index of a foreign key does not exist"))?;
    let attnums: Vec<i16> = parent_index.columns.iter().map(|c| c.attnum).collect();
    let parent_perm = index_perm(&attnums, &fk.parent_cols)
        .ok_or_else(|| Error::internal("the unique index does not match the foreign key"))?;
    let child_index = if cmp.iter().all(|c| c.is_direct()) {
        child.rel.indexes.iter().find_map(|i| {
            let attnums: Vec<i16> = i.columns.iter().map(|c| c.attnum).collect();
            prefix_perm(&attnums, &fk.child_cols).map(|perm| (i.clone(), perm))
        })
    } else {
        None
    };
    let plan = Arc::new(FkPlan {
        fk: Arc::clone(fk),
        child,
        parent,
        cmp,
        parent_index,
        parent_perm,
        child_index,
    });
    ctx.ri.insert_plan(Arc::clone(&plan));
    Ok(plan)
}

/// 表を開く（同じ文の中では 1 回だけ）。書き込む相手として開いたものが、読むだけの開き方を兼ねる。
fn open_cached(ctx: &mut ExecCtx<'_>, oid: Oid, for_write: bool) -> Result<Arc<RiRel>> {
    if let Some(r) = ctx.ri.rel(oid)
        && (!for_write || r.checker.is_some())
    {
        return Ok(Arc::clone(r));
    }
    let rel = Arc::new(RiRel::open(ctx, oid, for_write)?);
    ctx.ri.insert_rel(oid, Arc::clone(&rel));
    Ok(rel)
}

/// `parent_index` の列順に対する FK のキーの並べ替え `perm` を求める。
///
/// `index_attnums` は索引のキー列（attnum、索引の列順）、`fk_cols` は FK の列（attnum、FK の列順）。
/// 索引の全列が FK の列に含まれ、かつ列数が同じときだけ `Some`（重複する FK 列は先に見つかった位置を使う）。
pub fn index_perm(index_attnums: &[i16], fk_cols: &[i16]) -> Option<Vec<usize>> {
    if index_attnums.len() != fk_cols.len() {
        return None;
    }
    let mut used = vec![false; fk_cols.len()];
    let mut perm = Vec::with_capacity(index_attnums.len());
    for a in index_attnums {
        let pos = fk_cols
            .iter()
            .enumerate()
            .position(|(i, c)| c == a && !used[i])?;
        used[pos] = true;
        perm.push(pos);
    }
    Some(perm)
}

/// 子の索引（FK-D12）: FK の列を先頭側に全部含む索引のうち、キー列数が最小のものの並べ替え。
/// 索引の先頭 `fk_cols.len()` 列が FK の列の並べ替えになっていれば使える。
pub fn prefix_perm(index_attnums: &[i16], fk_cols: &[i16]) -> Option<Vec<usize>> {
    if index_attnums.len() < fk_cols.len() || fk_cols.is_empty() {
        return None;
    }
    index_perm(&index_attnums[..fk_cols.len()], fk_cols)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perm_reorders_to_index_order() {
        // 索引 (b, a)、FK の列 (a, b) → 索引位置 0 には FK の 1 番目（b）が入る。
        assert_eq!(index_perm(&[2, 1], &[1, 2]), Some(vec![1, 0]));
        assert_eq!(index_perm(&[1, 2], &[1, 2]), Some(vec![0, 1]));
    }

    #[test]
    fn perm_rejects_mismatch() {
        assert_eq!(index_perm(&[1], &[1, 2]), None);
        assert_eq!(index_perm(&[1, 3], &[1, 2]), None);
        assert_eq!(index_perm(&[1, 1], &[1, 2]), None);
    }

    #[test]
    fn prefix_perm_allows_extra_trailing_columns() {
        assert_eq!(prefix_perm(&[2, 1, 9], &[1, 2]), Some(vec![1, 0]));
        assert_eq!(prefix_perm(&[1], &[1, 2]), None);
        assert_eq!(prefix_perm(&[3, 1, 2], &[1, 2]), None);
        assert_eq!(prefix_perm(&[1], &[]), None);
    }
}
