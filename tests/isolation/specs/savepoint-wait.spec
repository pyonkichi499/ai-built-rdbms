# SAVEPOINT とロック待ち。
#
# セーブポイントの中で書いた行を待っている相手は、ROLLBACK TO で（トランザクション全体の終了を待たず）
# すぐに動き出す。RELEASE したあとは、トランザクション全体の終了まで待つ（RELEASE した分を含む外側へ戻っても、待ちは解けない。PostgreSQL と同じ）。
# 外側で取った行ロックは、中で強くして戻しても残る。

setup
{
  CREATE TABLE spw_t (id int PRIMARY KEY, v int);
  INSERT INTO spw_t VALUES (1, 10), (2, 20);
}

teardown
{
  DROP TABLE spw_t;
}

session a
step a_b { BEGIN; }
step a_sp { SAVEPOINT s; }
step a_sp2 { SAVEPOINT s2; }
step a_rel2 { RELEASE s2; }
step a_upd { UPDATE spw_t SET v = v + 1 WHERE id = 1; }
step a_lock_share { SELECT id FROM spw_t WHERE id = 1 FOR SHARE; }
step a_lock_upd { SELECT id FROM spw_t WHERE id = 1 FOR UPDATE; }
step a_rb_to { ROLLBACK TO s; }
step a_rel { RELEASE s; }
step a_c { COMMIT; }
step a_r { ROLLBACK; }

session b
step b_upd { UPDATE spw_t SET v = v * 10 WHERE id = 1; }
step b_del { DELETE FROM spw_t WHERE id = 1; }
step b_lock { SELECT id FROM spw_t WHERE id = 1 FOR UPDATE; }

session c
step c_sel { SELECT id, v FROM spw_t ORDER BY id; }

# ROLLBACK TO で待ちが解け、元の値（10）を基に更新される。a のトランザクションはまだ続いている
permutation a_b a_sp a_upd b_upd a_rb_to c_sel a_c c_sel
# RELEASE では解けず、COMMIT で最新の値（11）を基に更新される
permutation a_b a_sp a_upd b_upd a_rel c_sel a_c c_sel
# 入れ子の外側へ戻っても解ける
permutation a_b a_sp a_sp2 a_upd a_rel2 b_upd a_rb_to c_sel a_c c_sel
# トランザクション全体のロールバックでも解ける
permutation a_b a_sp a_upd b_upd a_r c_sel
# DELETE も同じ
permutation a_b a_sp a_upd b_del a_rb_to c_sel a_c c_sel
permutation a_b a_sp a_upd b_del a_rel a_c c_sel
# 行ロック（FOR UPDATE）
permutation a_b a_sp a_lock_upd b_lock a_rb_to a_c c_sel
permutation a_b a_sp a_lock_upd b_lock a_rel a_c c_sel
# 外側の FOR SHARE は、中で FOR UPDATE にして戻しても残る（b は COMMIT まで待つ）
permutation a_b a_lock_share a_sp a_lock_upd a_rb_to b_lock a_c c_sel
