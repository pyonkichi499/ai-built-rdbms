//! 参照整合性（FK。`m5/07`）。
//!
//! トリガーも SPI も使わない。行の書き込みの直後に呼ぶフック（`after_*`）がイベントを `ctx.ri` に積み、
//! 文の終わり（`finish_statement`）にキューを空になるまで処理する（子の検査、親側の検査、action）。
pub mod action;
pub mod check;
pub mod keys;
pub mod queue;
pub mod rel;

use self::queue::{RiEvent, RiOp, events_after_delete, events_after_insert, events_after_update};
use super::ExecCtx;
use crate::catalog::fk::FkAction;
use crate::error::Result;
use crate::storage::RelHandle;
use crate::types::{Datum, Tid};

/// 行の挿入の直後に呼ぶ。
pub fn after_insert(
    ctx: &mut ExecCtx<'_>,
    rel: &RelHandle,
    tid: Tid,
    new_row: &[Datum],
) -> Result<()> {
    if rel.ri.is_empty() {
        return Ok(());
    }
    let evs = events_after_insert(&rel.ri, tid, new_row);
    ctx.ri.push_all(evs, &ctx.mem)
}

/// 行の更新の直後に呼ぶ。
pub fn after_update(
    ctx: &mut ExecCtx<'_>,
    rel: &RelHandle,
    old_tid: Tid,
    old_row: &[Datum],
    new_tid: Tid,
    new_row: &[Datum],
) -> Result<()> {
    if rel.ri.is_empty() {
        return Ok(());
    }
    let own = ctx.txn.xid;
    let evs = {
        let storage = ctx.storage;
        let snap = ctx.snapshot;
        let mut made_by_self = || {
            storage
                .fetch(rel, snap, old_tid)
                .ok()
                .flatten()
                .map(|t| own == Some(t.xmin))
        };
        events_after_update(&rel.ri, new_tid, old_row, new_row, &mut made_by_self)
    };
    ctx.ri.push_all(evs, &ctx.mem)
}

/// 行の削除の直後に呼ぶ。
pub fn after_delete(ctx: &mut ExecCtx<'_>, rel: &RelHandle, old_row: &[Datum]) -> Result<()> {
    if rel.ri.is_empty() {
        return Ok(());
    }
    let evs = events_after_delete(&rel.ri, old_row);
    ctx.ri.push_all(evs, &ctx.mem)
}

/// 文の終わりに 1 回呼ぶ。キューが空、または処理の最中（action の書き込みが積んだイベントは外側のループが
/// 処理する）なら何もしない。
pub fn finish_statement(ctx: &mut ExecCtx<'_>) -> Result<()> {
    if ctx.ri.is_draining() || ctx.ri.is_empty() {
        return Ok(());
    }
    ctx.ri.set_draining(true);
    let r = drain(ctx);
    ctx.ri.set_draining(false);
    if r.is_err() {
        ctx.ri.clear(&ctx.mem);
    }
    r
}

fn drain(ctx: &mut ExecCtx<'_>) -> Result<()> {
    // 文本体の変更を、これから取るスナップショットから見えるようにする。
    ctx.txn.command_counter_increment()?;
    while let Some(ev) = ctx.ri.pop(&ctx.mem)? {
        ctx.check_interrupts()?;
        match ev {
            RiEvent::CheckParent { fk, child_tid, key } => {
                check::check_parent(ctx, &fk, child_tid, &key)?;
            }
            RiEvent::ParentKeyGone {
                fk,
                op,
                old_key,
                new_key,
            } => {
                let act = match op {
                    RiOp::Delete => fk.on_delete,
                    RiOp::Update => fk.on_update,
                };
                match act {
                    FkAction::NoAction => check::parent_key_gone(ctx, &fk, &old_key, true)?,
                    FkAction::Restrict => check::parent_key_gone(ctx, &fk, &old_key, false)?,
                    FkAction::Cascade => {
                        action::cascade(ctx, &fk, op, &old_key, new_key.as_deref())?;
                    }
                    FkAction::SetNull | FkAction::SetDefault => {
                        action::set_null_or_default(ctx, &fk, op, &old_key, act)?;
                        // FK-D11: 既定値が消した親のキーと同じだと子のキーが変わらないので、再検査する。
                        check::parent_key_gone(ctx, &fk, &old_key, true)?;
                    }
                }
            }
        }
    }
    Ok(())
}
