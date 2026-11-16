# 引き継ぎメモ（M5 の並列作業）

作成: 2026-11-16 14:50 JST、更新: 15:45 JST（セッション 4bbde9dc の会話でしか分からない情報をまとめたもの。作業を統合し終えたらこのファイルは消す）

## 1. 全体の状況

- dev の HEAD は `2182f39` のまま（今回の作業はまだ dev に入っていない）。origin/dev より 9 コミット先行で未 push（push はホストで行う）。
- M5 の残りを 7 タスクに分け、Workflow で worktree ごとに並列で実装している。流れは「実装 → 独立レビュー（PG 17 と突き合わせ）→ 修正 → dev へ統合 → 全体テスト → PROGRESS.md 更新」。
- 動いている Workflow は 2 つ（どちらもセッション 4bbde9dc のバックグラウンド）:
  - `wf_8aaa460f-e51`（m5-parallel-push）: 7 タスクの実装・レビュー・修正。最後に、生き残ったブランチを統合する Integrate エージェントと Docs エージェントが dev 上で動く。
  - `wf_a8870001-5cd`（m5-recover）: API の応答切れで止まった datetime・alter・dmlcte の引き継ぎ。**15:40 JST に終了**。dmlcte は修正まで完了、datetime と alter は再び API 切れで停止。統合はしないので、3 つとも別途 dev へ統合する。
- **セッションを終了すると、この 2 つの Workflow は止まる。** `/model` でモデルを切り替えるだけなら同じセッションのまま続く。新しいセッションでは `resumeFromRunId` が使えない（同じセッション内でしか使えない）ので、下の表の worktree から手で引き継ぐ。
- 進み具合の確認: 各エージェントのログは `~/.claude/projects/-home-hiroshi-work-private-github-ai-built-rdbms/4bbde9dc-9555-438e-b21c-8ba056aad719/subagents/workflows/<run id>/`（`journal.jsonl` に完了した結果、`agent-*.meta.json` にラベルと worktree）。スクリプトは同じ場所の `../../workflows/scripts/` と scratchpad の `m5-recover.js`。

## 2. タスクごとの状態（14:40 JST 時点）

worktree はすべて `.claude/worktrees/` の下。どれも開始時に「LICENSE だけの Initial commit」を指していたので、エージェントが `git reset --hard dev`（2182f39）で dev に付け替えてから作業した。

| タスク | worktree（ブランチは `worktree-<名前>`） | 状態 | ポート / CARGO_TARGET_DIR |
|---|---|---|---|
| vacuum: 簡易削除・VACUUM の索引掃除・VACUUM FULL | `wf_8aaa460f-e51-1` | 実装・レビュー・修正済み（HEAD `555a783`）。統合待ち | 5501 / `/home/sandbox/cargo-target-vacuum` |
| prepare: PREPARE/EXECUTE/DEALLOCATE/DISCARD・pg_prepared_statements・Extended の COPY・COPY TO STDOUT | `wf_8aaa460f-e51-2` | 実装・レビュー済み。修正中（未コミットの変更あり） | 5502 / `…-prepare` |
| arrays: 配列型の拡充・uuid | `wf_8aaa460f-e51-3` | 実装中（API 切れのあと再試行中） | 5503 / `…-arrays` |
| datetime: time / interval | `wf_8aaa460f-e51-4` | **3 回とも API 切れで停止**。3 コミット（HEAD `33881c3`: AT TIME ZONE・timezone()・generate_series(timestamptz)・SET TIME ZONE）＋未コミットの変更 15 ファイル。続きの実装・レビュー・修正が必要 | 5504 / `…-datetime` |
| alter: ADD COLUMN の DEFAULT/NOT NULL・複数アクションなど | `wf_a8870001-5cd-2` | **3 回とも API 切れで停止**。成果はパーサの未コミット変更（ast.rs・parser/ddl.rs・ddl_index.rs）のみ。最初から実装し直しが必要 | 5505 / `…-alter` |
| dmlcte: データ変更 CTE・INSERT ... ON CONFLICT | `wf_8aaa460f-e51-6` | 実装・レビュー・修正済み（HEAD `b1c4eb4`、未コミットなし。指摘 6 件をすべて修正）。統合待ち。統合後に KD-25 を MERGE だけにし、difffuzz のデータ変更 CTE の除外の針を外して流し直す | 5506 / `…-dmlcte` |
| donecheck: done-check.sh の MISSING 解消（テスト・スクリプト・文書） | `wf_8aaa460f-e51-7` | 実装中（再試行中。8 コミット） | 5507 / `…-donecheck` |

使わない worktree: `wf_8aaa460f-e51-5`（最初の alter。空）。

前のセッションの worktree `agent-*` 7 本のうち、`agent-a7b6f…`・`agent-a83d6…`・`agent-a8545…` は中断分を WIP コミット（`0ab96f9` / `1482a06` / `f96e21b`）に退避したもの。それぞれ vacuum / prepare / arrays に cherry-pick 済み。残り 4 本は dev に取り込み済みで未コミットの変更なし。統合が済んだら全部消してよい（locked は `git worktree remove --force --force`）。

## 3. 分かっている注意点

- **dmlcte の worktree（-6）は、一時 2 つのエージェントが同時に編集していた**（12:50〜13:14 JST ごろ）。最後の修正エージェントが状態を確かめ、fmt・clippy・test（dev 由来の savepoint 3 件の失敗を除く）と関連 slt 19 本（pg・yuzhu）を通してコミットした。統合後に全体のテストをもう一度流すこと。
- dmlcte のレビュー指摘（すべて `b1c4eb4` で修正済み。記録として残す）:
  - 主文が参照しないデータ変更 CTE の実行順。PG 17 は後ろの CTE から実行するが、yuzhu は前から実行している（`executor/nodes/cte_scan.rs:116`）。
  - `cargo test -p yuzhu-core` がコンパイルできない（BoundInsert などに足した欄に単体テストが追従していない）。
  - CTE の本体にある DML が自分の WITH を持つと、yuzhu は 42601 になる。
  - ON CONFLICT の推論句の WHERE を ParseExprKind::Where で解析しているため、副問い合わせが通ってしまう（PG は 0A000）。
- prepare のレビュー指摘（修正中）:
  - セーブポイントがあるブロックで文が失敗しても、ROLLBACK TO までロックを放さない（デッドロックのあとの挙動が PG と違う）。
  - Extended で始めた COPY の最中に想定外のメッセージが来ても、FATAL にしない。
  - `COPY pg_roles TO STDOUT` が通ってしまう（PG は 42809）。
  - COPY TO の対象表を解決するときのエラーの差。
- prepare のエージェントが dev 本体の不具合を直した（`bc56ce1`）: SAVEPOINT のあるブロックで文が失敗すると ROLLBACK TO が 3B001 になっていた問題で、M5-LKW-Q1 と SAVEPOINT がぶつかっていた。dev で `session::tests` の savepoint 3 件が失敗するのはこれが原因。
- 簡易削除が入ると、crash_sim の変異テスト `detects_index_split_in_two_records` が vacuum 以外のブランチでは失敗する（vacuum ブランチ側で直してある）。
- API の応答切れ（`No response from API (waited 3m, then 10m on the retry)`）でエージェントが何度も止まった。止まったエージェントは、未コミットの変更を残したまま `failed` になる。

## 4. 次にやること

1. 動いている Workflow が終わるのを待つ（同じセッションの場合）。新しいセッションなら、上の表の worktree ごとに、未コミットの変更を確かめてから続きをエージェントに任せる。
2. datetime の続きをやる（worktree `wf_8aaa460f-e51-4` の未コミットの変更を確かめてから）。alter をやり直す（`wf_a8870001-5cd-2` のパーサの変更から。PROGRESS.md と QUESTIONS.md の M5-LKW-Q6 を参照）。
3. `wf_8aaa460f-e51` の Integrate が取り込まなかったブランチ（datetime・dmlcte・alter と、失敗したもの）を dev に `git merge --no-ff` で統合する。統合後は、cargo の fmt / clippy / test、`tests/run.sh` の pg・yuzhu × simple・extended、isolation、yuzhu の `--restart` / `--crash` を流す。
4. PROGRESS.md を最新化し（11/08 のあと、SAVEPOINT・RETURNING・FK と今回の作業が抜けている）、`tests/done-check.sh` で M5 の完了判定を流す。
5. 統合が済んだ worktree・ブランチ、`/home/sandbox/cargo-target-*`、`/home/sandbox/yuzhu-data-*` を片付け、このファイルを消す。

## 5. 補足

- 以前の引き継ぎ資料（2026-10-04、Docker への移行時。中身は古い）はこのファイルで上書きした。`git show 5e42f81:HANDOFF.md` で読める。その「ユーザーの作業スタイル」の節はいまも有効（CLAUDE.md の「作業の進め方」とほぼ同じ）。
- 時刻はすべて JST で書く。
