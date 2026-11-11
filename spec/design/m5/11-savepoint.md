# 11 SAVEPOINT（サブトランザクション）

M5 の D2 / D50（M6 送り）を覆して実装した。`SAVEPOINT` / `RELEASE [SAVEPOINT]` / `ROLLBACK [WORK|TRANSACTION] TO [SAVEPOINT]` が PostgreSQL 17 と同じ結果になる（PL/pgSQL の例外ブロックはなし）。

## 設計

- **サブトランザクションは自前の XID を持つ。** XID は SAVEPOINT 時ではなく、そのレベルの最初の書き込み（行ロックを含む）の直前に採番する（`Session::ensure_write_xids`）。最上位の XID が先に要る。
- **セッション側**（`Transaction.subs: Vec<SubXact>`）: 開いているレベルの名前、自分の XID、RELEASE された子の XID（`merged`）、SAVEPOINT 時点の `pending_creates` / `pending_unlinks` の長さ、パラメータの写し（`SettingsMark`）。`Transaction.xid` は最上位の XID のまま。書き込みは `Transaction::write_xid()`（最も内側のレベルの XID）を使う。
- **ProcArray**: サブトランザクションは普通の実行中 XID として running に入り、`sub_top`（sub → top）と `subs`（top → sub 一覧）を持つ。スナップショットは自分のサブトランザクション全部を `xip` から除き、`Snapshot.own_subs` に入れる（`Snapshot::is_own` が最上位とサブの両方を見る）。ROLLBACK TO で終わったサブは `finish(Aborted)` で表から消え、ただの中断 XID に戻る。最上位の `finish` は生きているサブをまとめて同じ状態にする（`P` の中）。
- **自分かどうかの判定**: MVCC（`visible` / `satisfies_update_env` / カタログ）は `Snapshot::is_own`。dirty / classify / 行ロックの MultiXact は `RunningXids::top_of`（ProcArray の `sub_top` 引き）で「同じ最上位か」を見る（`VisEnv::is_own`、`XmaxEnv::is_mine`）。
- **clog / WAL**: RELEASE は何も書かない。ROLLBACK TO は中断する各 XID に XACT ABORT レコード（`rec.xid` = サブの XID。そのレベルで作ったファイルは最初のレコードの `rels`、あれば WAL を flush）を書き、clog を ABORTED にする。最上位の COMMIT レコードは**コミットするサブの XID を全部**持つ（`XactRecord.subs`。メインデータの予約欄 `[12..16]` を `nsubs` に使い、旧形式 = 0 と互換。上限 `MAX_SUBXACTS_PER_RECORD` = 32768、超えると 54000）。REDO は COMMIT のサブを COMMITTED にする。ABORT レコードにサブは載せない（clog が IN_PROGRESS のまま残ったものは中断扱い = クラッシュ後も同じ）。
- **ロック**: サブの XID も `TransactionId` ロックを持つ。ROLLBACK TO は中断したレベル自身の XID ロックを解放して待ち手を起こす。RELEASE されて中断されたレベルのロックは、最上位の終了まで持つ（PostgreSQL と同じ挙動を実機で確認: 入れ子の外側に戻っても待ち手は動かない）。リレーションロックは ROLLBACK TO でも解放しない（KD-4）。
- **行ロック**: 外側が取った行ロックを内側がより強く取り直すと、MultiXact（外側の XID と内側の XID）にして、内側の ROLLBACK TO で外側のロックが残るようにする（`plan_lock`）。外側が行ロックした行を内側が UPDATE / DELETE して戻すと、外側のロックは失われる（更新者を MultiXact に入れない D6。KD-4）。
- **DDL / ファイル**: `pending_creates` / `pending_unlinks` は 1 本のまま。ROLLBACK TO は SAVEPOINT 時点の長さより後ろを `split_off` して、作ったファイルを消し、消す予定を捨てる。カタログの行は MVCC で見えなくなる。
- **パラメータ**: SAVEPOINT で `session` / `current` の写しを取り、ROLLBACK TO で戻す（SET も SET LOCAL も）。RELEASE は残す。
- **文の流れ**: `SAVEPOINT` はブロック内だけ（ブロック外 25P01）。失敗状態では `ROLLBACK TO` だけが通り、成功するとブロックに戻る（存在しない名前は 3B001 で失敗のまま）。COMMIT / ROLLBACK は開いたセーブポイントをまとめて終える。

## 試験

- slt: `tests/slt/m5/savepoint/{basic,ddl_settings,two_conn}.slt`（pg でも通る）。
- isolation: `tests/isolation/specs/savepoint-wait.spec`（期待は本物の PG 17 で生成）。
- 再起動 / クラッシュ: `tests/restart/m5/10-savepoint-commit`（both）、`11-savepoint-open-crash`（crash）。
- crash_sim: ワークロード `savepoint_bank`（全クラッシュ点の総当たり）。
- 単体: `session::tests::{rollback_to_savepoint_undoes_rows_and_deletes, release_merges_into_the_enclosing_level, rollback_to_leaves_a_failed_block, savepoints_undo_ddl_and_settings, a_whole_rollback_ends_open_savepoints}`。
