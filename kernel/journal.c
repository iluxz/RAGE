// SPDX-License-Identifier: GPL-2.0 -*-
/*
 * RAGEFS journal — redo log, exactly the protocol src/diskfs.rs speaks.
 *
 * slot layout inside the journal area:
 *   block journal_start            -> journal header {head, tail, txid, slots}
 *   blocks after that, in PAIRS    -> slots: [header block][data block]
 *
 * a transaction: append J_BLOCK records, then J_COMMIT.
 * crash before COMMIT  -> discard (records ignored)
 * crash after COMMIT   -> replay on mount (apply data blocks in order)
 * replay is idempotent, so re-applying is always safe.
 *
 * commit order is stricter than the rust side: records are synced BEFORE the
 * commit record is written, so a durable COMMIT always implies durable records
 * (no garbage-apply window).
 */
#include <linux/slab.h>
#include <linux/kernel.h>
#include <linux/delay.h>	/* msleep: BISECTION4 staging */

#include "rage.h"

static void slot_blocks(const struct rage_super *raw, __u32 slot, __u64 *hb, __u64 *db)
{
	/* slot 0 starts at journal_start+1, each slot takes 2 blocks */
	__u64 base = le32_to_cpu(raw->journal_start) + 1 + (__u64)slot * 2;

	*hb = base;
	*db = base + 1;
}

static __u32 journal_slots(const struct rage_super *raw)
{
	/* header takes 1 block; remaining blocks in pairs */
	return (le32_to_cpu(raw->journal_blocks) - 1) / 2;
}

static int jh_read(struct rage_sb_info *sbi, struct rage_journal_hdr *out)
{
	struct buffer_head *bh;
	__u64 jblk = le32_to_cpu(sbi->raw.journal_start);

	bh = sb_bread(sbi->sb, jblk);
	if (!bh)
		return -EIO;
	memcpy(out, bh->b_data, sizeof(*out));
	brelse(bh);
	if (memcmp(out->magic, RAGE_JMAGIC, 8) != 0)
		return -EIO;
	return 0;
}

/* journal header is written directly (it is metadata about the journal itself,
 * never a record target). marked dirty; the next txn sync flushes it. */
static void jh_write(struct rage_sb_info *sbi, const struct rage_journal_hdr *jh)
{
	struct buffer_head *bh;
	__u64 jblk = le32_to_cpu(sbi->raw.journal_start);

	bh = sb_getblk(sbi->sb, jblk);
	if (!bh)
		return;
	memcpy(bh->b_data, jh, sizeof(*jh));
	set_buffer_uptodate(bh);
	mark_buffer_dirty(bh);
	brelse(bh);
}

/*
 * replay committed-but-unapplied transactions. called on mount if state==DIRTY.
 * returns number of blocks applied, or -errno.
 */
int rage_journal_replay(struct super_block *sb)
{
	struct rage_sb_info *sbi = RAGE_SB(sb);
	struct rage_journal_hdr jh;
	__u32 committed[32];
	__u32 ncommitted = 0;
	__u32 slots, slot, guard, applied = 0;
	int i, ret;

	ret = jh_read(sbi, &jh);
	if (ret)
		return ret;
	slots = le32_to_cpu(jh.slots);
	if (slots == 0 || slots > 4096)
		return -EIO;

	slot = le32_to_cpu(jh.tail);
	if (slot == le32_to_cpu(jh.head)) {
		/* nothing pending */
		sbi->raw.state = cpu_to_le32(RAGE_STATE_CLEAN);
		rage_write_super_blk(NULL, sbi);
		return 0;
	}

	/* pass 1: collect committed txids */
	guard = 0;
	while (slot != le32_to_cpu(jh.head) && guard < slots) {
		__u64 hb, db;
		struct buffer_head *bh;

		slot_blocks(&sbi->raw, slot, &hb, &db);
		bh = sb_bread(sb, hb);
		if (!bh)
			return -EIO;
		if ((u8)bh->b_data[0] == RAGE_J_COMMIT && ncommitted < ARRAY_SIZE(committed)) {
			__u64 tx;

			memcpy(&tx, bh->b_data + 1, sizeof(tx));
			committed[ncommitted++] = (__u32)tx; /* low 32: ids are small */
		}
		brelse(bh);
		slot = (slot + 1) % slots;
		guard++;
	}

	/* pass 2: apply committed tx blocks in journal order */
	guard = 0;
	slot = le32_to_cpu(jh.tail);
	while (slot != le32_to_cpu(jh.head) && guard < slots) {
		__u64 hb, db;
		struct buffer_head *hbh, *dbh;

		slot_blocks(&sbi->raw, slot, &hb, &db);
		hbh = sb_bread(sb, hb);
		if (!hbh)
			return -EIO;
		if ((u8)hbh->b_data[0] == RAGE_J_BLOCK) {
			__u64 tx;

			memcpy(&tx, hbh->b_data + 1, sizeof(tx));
			for (i = 0; i < (__u32)ncommitted; i++) {
				if (committed[i] == (__u32)tx) {
					__u64 target;

					memcpy(&target, hbh->b_data + 9, sizeof(target));
					dbh = sb_bread(sb, db);
					if (!dbh) {
						brelse(hbh);
						return -EIO;
					}
					{
						struct buffer_head *tbh = sb_getblk(sb, target);

						if (tbh) {
							memcpy(tbh->b_data, dbh->b_data,
							       RAGE_BLOCK_SIZE);
							set_buffer_uptodate(tbh);
							mark_buffer_dirty(tbh);
							brelse(tbh);
						}
					}
					brelse(dbh);
					applied++;
				}
			}
		}
		brelse(hbh);
		slot = (slot + 1) % slots;
		guard++;
	}

	/* reset journal, mark clean */
	sync_blockdev(sb->s_bdev);
	memset(&jh, 0, sizeof(jh));
	memcpy(jh.magic, RAGE_JMAGIC, 8);
	jh.slots = cpu_to_le32(journal_slots(&sbi->raw));
	jh_write(sbi, &jh);
	sbi->raw.state = cpu_to_le32(RAGE_STATE_CLEAN);
	rage_write_super_blk(NULL, sbi);
	sync_blockdev(sb->s_bdev);
	return applied;
}

int rage_txn_begin(struct rage_txn *tx, struct rage_sb_info *sbi)
{
	memset(tx, 0, sizeof(*tx));
	tx->sbi = sbi;
	tx->rec = kvmalloc_array(RAGE_TXN_MAX, sizeof(*tx->rec), GFP_KERNEL);
	if (!tx->rec)
		return -ENOMEM;
	memcpy(&tx->raw_backup, &sbi->raw, sizeof(sbi->raw));

	pr_info("ragefs: txn begin jh_read\n");
	if (jh_read(sbi, &tx->jh)) {
		kvfree(tx->rec);
		tx->rec = NULL;
		return -EIO;
	}
	tx->jh.txid = cpu_to_le64(le64_to_cpu(tx->jh.txid) + 1);
	tx->txid = le64_to_cpu(tx->jh.txid);

	/* mark fs dirty — durable before any record applies (synced in commit)
	 * BISECTION6 cut was RESTORED: the freeze was the stack overflow at
	 * txn_commit_batch (fixed), not this write. */
	sbi->raw.state = cpu_to_le32(RAGE_STATE_DIRTY);
	rage_write_super_blk(NULL, sbi);
	return 0;
}

/* queue a full block for the journal. duplicates collapse (last data wins). */
int rage_txn_write(struct rage_txn *tx, __u64 blk, const void *data)
{
	__u32 i;

	for (i = 0; i < tx->n; i++) {
		if (tx->rec[i].target == blk) {
			memcpy(tx->rec[i].data, data, RAGE_BLOCK_SIZE);
			return 0;
		}
	}
	if (tx->n >= RAGE_TXN_MAX)
		return -ENOSPC;
	tx->rec[tx->n].target = blk;
	memcpy(tx->rec[tx->n].data, data, RAGE_BLOCK_SIZE);
	tx->n++;
	return 0;
}

/* bread that respects the txn overlay. caller must brelse(). */
struct buffer_head *rage_tx_bread(struct rage_txn *tx, struct super_block *sb, __u64 blk)
{
	struct buffer_head *bh;
	__u32 i;

	if (tx) {
		for (i = 0; i < tx->n; i++) {
			if (tx->rec[i].target == blk) {
				bh = sb_getblk(sb, blk);
				if (!bh)
					return NULL;
				memcpy(bh->b_data, tx->rec[i].data, RAGE_BLOCK_SIZE);
				set_buffer_uptodate(bh);
				return bh;
			}
		}
	}
	/* no queued write: disk state is exactly what the txn sees */
	return sb_bread(sb, blk);
}

/* one durable batch: records -> sync -> COMMIT -> sync -> apply -> sync */
static int txn_commit_batch(struct rage_txn *tx, __u32 from, __u32 count)
{
	struct rage_sb_info *sbi = tx->sbi;
	struct super_block *sb = sbi->sb;
	/* BISECTION10: was `struct rage_journal_hdr jh = tx->jh;` — a 4KB
	 * stack copy. fill_super(tx 6.3KB) -> rage_txn_commit(jh 4.1KB) ->
	 * this frame(4.1KB) + the mount syscall path (~3.5KB) exceeded the
	 * 16KB kernel stack at THIS function's prologue → double-fault panic
	 * → the machine-wide halt. operate on tx->jh in place. */
	struct rage_journal_hdr *jh = &tx->jh;
	__u32 slots = le32_to_cpu(jh->slots);
	__u32 i;

	pr_info("ragefs: txn batch entry\n");
	msleep(1000); /* BISECTION4: stage for grabber */
	pr_info("ragefs: txn batch entry awake\n");

	/* journal must be on disk before anything real changes */
	for (i = 0; i < count; i++) {
		__u64 hb, db;
		struct buffer_head *bh;

		if (le32_to_cpu(jh->head) >= slots) {
			/* all prior records were applied + synced, safe to wrap */
			jh->head = 0;
			jh->tail = 0;
		}
		slot_blocks(&sbi->raw, le32_to_cpu(jh->head), &hb, &db);
		bh = sb_getblk(sb, hb);
		if (!bh)
			return -EIO;
		memset(bh->b_data, 0, RAGE_BLOCK_SIZE);
		bh->b_data[0] = RAGE_J_BLOCK;
		memcpy(bh->b_data + 1, &tx->txid, 8);
		memcpy(bh->b_data + 9, &tx->rec[from + i].target, 8);
		set_buffer_uptodate(bh);
		mark_buffer_dirty(bh);
		brelse(bh);
		if (i == 0) {
			pr_info("ragefs: txn slot0 hdr written\n");
			msleep(1000); /* BISECTION4: stage for grabber */
			pr_info("ragefs: txn slot0 awake\n");
		}

		bh = sb_getblk(sb, db);
		if (!bh)
			return -EIO;
		memcpy(bh->b_data, tx->rec[from + i].data, RAGE_BLOCK_SIZE);
		set_buffer_uptodate(bh);
		mark_buffer_dirty(bh);
		brelse(bh);

		jh->head = cpu_to_le32(le32_to_cpu(jh->head) + 1);
	}
	pr_info("ragefs: txn sync records\n");
	msleep(1000); /* BISECTION4: stage for grabber */
	pr_info("ragefs: txn records awake\n");
	sync_blockdev(sb->s_bdev);	/* records durable — BISECTION2 RESTORED:
				 * read path (block_read_full_folio) issues
				 * real device reads, so applied data must
				 * reach the device before write_iter returns */

	/* commit record */
	if (le32_to_cpu(jh->head) >= slots) {
		jh->head = 0;
		jh->tail = 0;
	}
	{
		__u64 hb, db;
		struct buffer_head *bh;

		slot_blocks(&sbi->raw, le32_to_cpu(jh->head), &hb, &db);
		bh = sb_getblk(sb, hb);
		if (!bh)
			return -EIO;
		memset(bh->b_data, 0, RAGE_BLOCK_SIZE);
		bh->b_data[0] = RAGE_J_COMMIT;
		memcpy(bh->b_data + 1, &tx->txid, 8);
		set_buffer_uptodate(bh);
		mark_buffer_dirty(bh);
		brelse(bh);
		jh->head = cpu_to_le32(le32_to_cpu(jh->head) + 1);
	}
	pr_info("ragefs: txn commit rec written\n");
	msleep(1000); /* BISECTION4: stage for grabber */
	pr_info("ragefs: txn commit rec awake\n");
	jh_write(sbi, jh);
	pr_info("ragefs: txn sync commit\n");
	msleep(1000); /* BISECTION4: stage for grabber */
	pr_info("ragefs: txn commit head awake\n");
	sync_blockdev(sb->s_bdev);	/* point of no return — BISECTION2 RESTORED */

	/* apply */
	for (i = 0; i < count; i++) {
		struct buffer_head *bh = sb_getblk(sb, tx->rec[from + i].target);

		if (!bh)
			return -EIO;
		memcpy(bh->b_data, tx->rec[from + i].data, RAGE_BLOCK_SIZE);
		set_buffer_uptodate(bh);
		mark_buffer_dirty(bh);
		brelse(bh);
	}
	pr_info("ragefs: txn sync apply\n");
	msleep(1000); /* BISECTION4: stage for grabber */
	pr_info("ragefs: txn apply awake\n");
	sync_blockdev(sb->s_bdev);	/* BISECTION2 RESTORED: applied blocks
				 * must be on the device for folio reads */

	/* tx->jh already updated in place — no write-back needed */
	return 0;
}

int rage_txn_commit(struct rage_txn *tx)
{
	struct rage_sb_info *sbi = tx->sbi;
	/* BISECTION10: the 4KB local `struct rage_journal_hdr jh` removed —
	 * combined with txn_commit_batch's copy it blew the 16KB kernel
	 * stack. reset section now operates on tx->jh in place. */
	__u32 slots, cap, done = 0;
	int ret = 0;

	pr_info("ragefs: txn commit entered\n");
	msleep(1000); /* BISECTION9: if a grabber post contains "entered",
		       * the machine survived the wake into txn_commit — the
		       * freeze is provably INSIDE the txn from here on. */

	if (!tx->rec) {
		tx->sbi = NULL;
		return 0;
	}
	slots = le32_to_cpu(tx->jh.slots);
	cap = slots > 1 ? slots - 1 : 1;	/* 1 slot reserved for COMMIT */

	/* split so every batch fits the journal; each batch is durable before
	 * the next starts, so a crash loses at most the batch in flight */
	while (done < tx->n && !ret) {
		__u32 count = min(tx->n - done, cap);

		if (le32_to_cpu(tx->jh.head) + count + 1 > slots) {
			/* journal full: everything before tail is applied+committed */
			tx->jh.head = 0;
			tx->jh.tail = 0;
		}
		ret = txn_commit_batch(tx, done, count);
		done += count;
	}

	/* all batches applied — reset journal, mark clean */
	memset(&tx->jh, 0, sizeof(tx->jh));
	memcpy(tx->jh.magic, RAGE_JMAGIC, 8);
	tx->jh.slots = cpu_to_le32(journal_slots(&sbi->raw));
	tx->jh.txid = cpu_to_le64(tx->txid);
	jh_write(sbi, &tx->jh);
	sbi->raw.state = cpu_to_le32(RAGE_STATE_CLEAN);
	rage_write_super_blk(NULL, sbi);
	pr_info("ragefs: txn sync reset\n");
	msleep(1000); /* BISECTION4: stage for grabber */
	pr_info("ragefs: txn reset awake\n");
	sync_blockdev(sbi->sb->s_bdev);	/* BISECTION2 RESTORED */

	kvfree(tx->rec);
	tx->rec = NULL;
	tx->sbi = NULL;
	pr_info("ragefs: txn commit done\n");
	msleep(1000); /* BISECTION4: stage for grabber */
	pr_info("ragefs: txn commit done awake\n");
	return ret;
}

void rage_txn_abort(struct rage_txn *tx)
{
	if (!tx->rec) {
		tx->sbi = NULL;
		return;
	}
	/* roll back in-memory super counters, leave disk untouched */
	memcpy(&tx->sbi->raw, &tx->raw_backup, sizeof(tx->sbi->raw));
	tx->sbi->raw.state = cpu_to_le32(RAGE_STATE_CLEAN);
	rage_write_super_blk(NULL, tx->sbi);
	kvfree(tx->rec);
	tx->rec = NULL;
	tx->sbi = NULL;
}
