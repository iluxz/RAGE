// SPDX-License-Identifier: GPL-2.0 -*-
/*
 * RAGEFS inodes + data path.
 * every mutation runs inside a journal transaction; reads go through sb_bread.
 */
#include <linux/slab.h>
#include <linux/writeback.h>

#include "rage.h"

/* ───────────────────────── disk inode io ───────────────────────── */

int rage_read_inode_blk(struct super_block *sb, __u32 ino, struct rage_inode *out)
{
	struct rage_sb_info *sbi = RAGE_SB(sb);
	struct buffer_head *bh;
	__u32 idx, blk, off;

	if (ino == 0 || ino > le32_to_cpu(sbi->raw.inode_count))
		return -EINVAL;
	idx = ino - 1;
	blk = le32_to_cpu(sbi->raw.inode_start) + idx / RAGE_INODES_PER_BLOCK;
	off = (idx % RAGE_INODES_PER_BLOCK) * RAGE_INODE_SIZE;

	bh = sb_bread(sb, blk);
	if (!bh)
		return -EIO;
	memcpy(out, bh->b_data + off, sizeof(*out));
	brelse(bh);
	return 0;
}

/* journal an inode-table block containing `ino` with data `di` */
void rage_write_inode_blk(struct rage_txn *tx, struct rage_sb_info *sbi, __u32 ino,
			  const struct rage_inode *di)
{
	struct buffer_head *bh;
	__u32 idx, blk, off;

	if (ino == 0 || ino > le32_to_cpu(sbi->raw.inode_count))
		return;
	idx = ino - 1;
	blk = le32_to_cpu(sbi->raw.inode_start) + idx / RAGE_INODES_PER_BLOCK;
	off = (idx % RAGE_INODES_PER_BLOCK) * RAGE_INODE_SIZE;

	bh = rage_tx_bread(tx, sbi->sb, blk);
	if (!bh)
		return;
	memcpy(bh->b_data + off, di, sizeof(*di));
	rage_txn_write(tx, blk, bh->b_data);
	brelse(bh);
}

/* journal the superblock (counters + state) */
void rage_write_super_blk(struct rage_txn *tx, struct rage_sb_info *sbi)
{
	struct buffer_head *bh;

	bh = sb_getblk(sbi->sb, 0);
	if (!bh)
		return;
	memset(bh->b_data, 0, RAGE_BLOCK_SIZE);
	memcpy(bh->b_data, &sbi->raw, sizeof(sbi->raw));
	if (tx)
		rage_txn_write(tx, 0, bh->b_data);
	else {
		/* direct (journal-protocol metadata: dirty/clean markers) */
		set_buffer_uptodate(bh);
		mark_buffer_dirty(bh);
	}
	brelse(bh);
}

/* ───────────────────────── block mapping ───────────────────────── */

/* logical file block -> physical block (0 = hole). read-only. */
__u32 rage_bmap_ro(struct super_block *sb, struct rage_inode *di, __u32 lb)
{
	struct buffer_head *bh;
	__u32 idx, phys;

	if (lb < RAGE_N_DIRECT)
		return le32_to_cpu(di->direct[lb]);
	if (di->indirect == 0)
		return 0;
	idx = lb - RAGE_N_DIRECT;
	if (idx >= RAGE_BLOCK_SIZE / 4)
		return 0;	/* beyond single-indirect capacity */
	bh = sb_bread(sb, le32_to_cpu(di->indirect));
	if (!bh)
		return 0;
	phys = le32_to_cpu(((__le32 *)bh->b_data)[idx]);
	brelse(bh);
	return phys;
}

int rage_alloc_block(struct rage_txn *tx, struct rage_sb_info *sbi, __u64 *out)
{
	struct rage_super *raw = &sbi->raw;
	__u64 total = le64_to_cpu(raw->total_blocks);
	__u32 bmblocks = le32_to_cpu(raw->bitmap_blocks);
	__u64 b;

	for (b = 0; b < total; b++) {
		__u64 bmb = le32_to_cpu(raw->bitmap_start) + b / (RAGE_BLOCK_SIZE * 8);
		__u32 boff = b % (RAGE_BLOCK_SIZE * 8);
		struct buffer_head *bh;
		__u8 byte;

		if (bmb - le32_to_cpu(raw->bitmap_start) >= bmblocks)
			break;
		bh = rage_tx_bread(tx, sbi->sb, bmb);
		if (!bh)
			return -EIO;
		byte = bh->b_data[boff / 8];
		if (byte & (1 << (boff % 8))) {
			brelse(bh);
			continue;	/* used */
		}
		bh->b_data[boff / 8] = byte | (1 << (boff % 8));
		rage_txn_write(tx, bmb, bh->b_data);
		brelse(bh);
		raw->free_blocks = cpu_to_le64(le64_to_cpu(raw->free_blocks) - 1);
		*out = b;
		return 0;
	}
	return -ENOSPC;
}

int rage_free_block(struct rage_txn *tx, struct rage_sb_info *sbi, __u64 b)
{
	struct rage_super *raw = &sbi->raw;
	__u64 bmb = le32_to_cpu(raw->bitmap_start) + b / (RAGE_BLOCK_SIZE * 8);
	__u32 boff = b % (RAGE_BLOCK_SIZE * 8);
	struct buffer_head *bh;

	bh = rage_tx_bread(tx, sbi->sb, bmb);
	if (!bh)
		return -EIO;
	bh->b_data[boff / 8] &= ~(1 << (boff % 8));
	rage_txn_write(tx, bmb, bh->b_data);
	brelse(bh);
	raw->free_blocks = cpu_to_le64(le64_to_cpu(raw->free_blocks) + 1);
	return 0;
}

/* ensure logical block exists, allocating if needed. returns physical block. */
int rage_bmap_alloc(struct rage_txn *tx, struct rage_sb_info *sbi,
		    struct rage_inode *di, __u32 lb, __u32 *phys_out)
{
	__u32 phys = rage_bmap_ro(sbi->sb, di, lb);
	__u64 p;
	int ret;

	if (phys != 0) {
		*phys_out = phys;
		return 0;
	}
	if (lb >= RAGE_N_DIRECT + RAGE_BLOCK_SIZE / 4)
		return -EFBIG;

	ret = rage_alloc_block(tx, sbi, &p);
	if (ret)
		return ret;
	phys = (__u32)p;
	if (lb < RAGE_N_DIRECT) {
		di->direct[lb] = cpu_to_le32(phys);
	} else {
		if (di->indirect == 0) {
			__u64 iblk;

			ret = rage_alloc_block(tx, sbi, &iblk);
			if (ret)
				return ret;
			di->indirect = cpu_to_le32(iblk);
		}
		{
			__u32 idx = lb - RAGE_N_DIRECT;
			struct buffer_head *bh = rage_tx_bread(tx, sbi->sb,
							      le32_to_cpu(di->indirect));

			if (!bh)
				return -EIO;
			((__le32 *)bh->b_data)[idx] = cpu_to_le32(phys);
			rage_txn_write(tx, le32_to_cpu(di->indirect), bh->b_data);
			brelse(bh);
		}
	}
	di->blocks = cpu_to_le32(le32_to_cpu(di->blocks) + 1);
	*phys_out = phys;
	return 0;
}

/* ───────────────────────── inode allocation ───────────────────────── */

/* find a free on-disk inode slot (2..count). skips slots whose VFS inode is
 * still alive (open-but-unlinked files) so we never recycle one live. */
int rage_alloc_inode_no(struct rage_txn *tx, struct rage_sb_info *sbi, __u32 *out)
{
	__u32 count = le32_to_cpu(sbi->raw.inode_count);
	__u32 ino;

	for (ino = 2; ino <= count; ino++) {
		struct rage_inode di;
		struct inode *live;

		if (rage_read_inode_blk(sbi->sb, ino, &di))
			return -EIO;
		if (le16_to_cpu(di.mode) != 0 || le16_to_cpu(di.nlink) != 0)
			continue;
		live = ilookup(sbi->sb, ino);
		if (live) {
			iput(live);
			continue;	/* still referenced — not safe to reuse */
		}
		sbi->raw.free_inodes = cpu_to_le64(le64_to_cpu(sbi->raw.free_inodes) - 1);
		*out = ino;
		return 0;
	}
	return -ENOSPC;
}

void rage_free_inode_no(struct rage_txn *tx, struct rage_sb_info *sbi, __u32 ino)
{
	struct rage_inode di;

	memset(&di, 0, sizeof(di));
	rage_write_inode_blk(tx, sbi, ino, &di);
	sbi->raw.free_inodes = cpu_to_le64(le64_to_cpu(sbi->raw.free_inodes) + 1);
}

/* ───────────────────────── data path ───────────────────────── */

/* journaled write-through: blocks land in the journal, then on disk, before
 * write_iter returns. no dirty pages to lose — "every write survives a power
 * cut" is a structural property here, not a promise. */
int rage_file_write(struct rage_txn *tx, struct rage_sb_info *sbi, struct inode *inode,
		    loff_t pos, const void *data, size_t len)
{
	struct rage_inode *di = &RAGE_I(inode)->di;
	size_t done = 0;
	int ret;

	while (done < len) {
		u64 p = (u64)pos + done;
		__u32 lb = p / RAGE_BLOCK_SIZE;
		__u32 in_off = p % RAGE_BLOCK_SIZE;
		__u32 phys, want;
		struct buffer_head *bh;

		ret = rage_bmap_alloc(tx, sbi, di, lb, &phys);
		if (ret)
			return ret;
		want = min_t(__u32, RAGE_BLOCK_SIZE - in_off, len - done);
		bh = rage_tx_bread(tx, sbi->sb, phys);
		if (!bh)
			return -EIO;
		memcpy(bh->b_data + in_off, (const u8 *)data + done, want);
		rage_txn_write(tx, phys, bh->b_data);
		brelse(bh);
		done += want;
	}
	{
		u64 end = (u64)pos + len;

		if (end > le64_to_cpu(di->size))
			di->size = cpu_to_le64(end);
	}
	di->mtime = cpu_to_le64(ktime_get_real_seconds());
	di->ctime = di->mtime;
	return 0;
}

/* shrink/grow a file, freeing blocks beyond the new size */
int rage_truncate(struct rage_txn *tx, struct rage_sb_info *sbi, struct inode *inode,
		  u64 new_size)
{
	struct rage_inode *di = &RAGE_I(inode)->di;
	__u32 old_blocks = (le64_to_cpu(di->size) + RAGE_BLOCK_SIZE - 1) / RAGE_BLOCK_SIZE;
	__u32 new_blocks = (new_size + RAGE_BLOCK_SIZE - 1) / RAGE_BLOCK_SIZE;
	__u32 lb;
	int ret = 0;

	if (new_blocks < old_blocks) {
		for (lb = new_blocks; lb < old_blocks; lb++) {
			__u32 phys = rage_bmap_ro(sbi->sb, di, lb);

			if (phys == 0)
				continue;
			ret = rage_free_block(tx, sbi, phys);
			if (ret)
				return ret;
			if (lb < RAGE_N_DIRECT)
				di->direct[lb] = 0;
		}
		if (new_blocks <= RAGE_N_DIRECT && di->indirect != 0) {
			ret = rage_free_block(tx, sbi, le32_to_cpu(di->indirect));
			if (ret)
				return ret;
			di->indirect = 0;
		}
		di->blocks = cpu_to_le32(new_blocks);
	}
	di->size = cpu_to_le64(new_size);
	di->mtime = cpu_to_le64(ktime_get_real_seconds());
	di->ctime = di->mtime;
	return 0;
}

/* ───────────────────────── vfs glue ───────────────────────── */

static void rage_fill_vfs_inode(struct inode *inode)
{
	struct rage_inode *di = &RAGE_I(inode)->di;
	struct timespec64 ts;

	inode->i_mode = le16_to_cpu(di->mode);
	set_nlink(inode, le16_to_cpu(di->nlink));
	inode->i_uid = make_kuid(&init_user_ns, le32_to_cpu(di->uid));
	inode->i_gid = make_kgid(&init_user_ns, le32_to_cpu(di->gid));
	inode->i_size = le64_to_cpu(di->size);
	inode->i_blocks = le64_to_cpu(di->blocks) * (RAGE_BLOCK_SIZE / 512);

	ts.tv_sec = le64_to_cpu(di->atime);
	ts.tv_nsec = 0;
	inode_set_atime_to_ts(inode, ts);
	ts.tv_sec = le64_to_cpu(di->mtime);
	inode_set_mtime_to_ts(inode, ts);
	ts.tv_sec = le64_to_cpu(di->ctime);
	inode_set_ctime_to_ts(inode, ts);

	if (S_ISREG(inode->i_mode)) {
		inode->i_fop = &rage_file_ops;
		inode->i_mapping->a_ops = &rage_aops;
		/* regular files NEED i_op->setattr: without it notify_change
		 * falls back to simple_setattr, which updates i_size in memory
		 * ONLY (never journaled) — File::set_len then "succeeds" while
		 * the on-disk size stays 0, and after inode eviction every stat
		 * reverts (rage format on ragefs produced a 393216-byte stub:
		 * the metadata footprint). keep frames small — no rage_txn or
		 * rage_journal_hdr locals anywhere (see journal.c note). */
		inode->i_op = &rage_file_inode_ops;
	} else if (S_ISDIR(inode->i_mode)) {
		inode->i_fop = &rage_dir_ops;
		inode->i_op = &rage_dir_inode_ops;
	} else {
		inode->i_op = &rage_file_inode_ops;
	}
}

struct inode *rage_iget(struct super_block *sb, __u32 ino)
{
	struct rage_sb_info *sbi = RAGE_SB(sb);
	struct inode *inode;

	if (ino == 0 || ino > le32_to_cpu(sbi->raw.inode_count))
		return ERR_PTR(-EINVAL);

	inode = iget_locked(sb, ino);
	if (!inode)
		return ERR_PTR(-ENOMEM);
	if (inode_state_read_once(inode) & I_NEW) {
		struct rage_inode *di = &RAGE_I(inode)->di;

		mutex_lock(&sbi->lock);
		if (rage_read_inode_blk(sb, ino, di)) {
			mutex_unlock(&sbi->lock);
			iget_failed(inode);
			return ERR_PTR(-EIO);
		}
		mutex_unlock(&sbi->lock);
		rage_fill_vfs_inode(inode);
		unlock_new_inode(inode);
	}
	return inode;
}

/* read path: page cache backed by direct block reads */
static int rage_get_block(struct inode *inode, sector_t iblock,
			  struct buffer_head *bh_result, int create)
{
	struct rage_sb_info *sbi = RAGE_SB(inode->i_sb);
	__u32 phys;

	mutex_lock(&sbi->lock);
	phys = rage_bmap_ro(inode->i_sb, &RAGE_I(inode)->di, (__u32)iblock);
	if (phys)
		map_bh(bh_result, inode->i_sb, phys);
	mutex_unlock(&sbi->lock);
	return 0;
}

static int rage_read_folio(struct file *file, struct folio *folio)
{
	return block_read_full_folio(folio, rage_get_block);
}

const struct address_space_operations rage_aops = {
	.read_folio = rage_read_folio,
};

/* write path: journaled write-through, page cache invalidated after commit */
static ssize_t rage_write_iter(struct kiocb *iocb, struct iov_iter *from)
{
	struct file *file = iocb->ki_filp;
	struct inode *inode = file_inode(file);
	struct rage_sb_info *sbi = RAGE_SB(inode->i_sb);
	loff_t pos = iocb->ki_pos;
	loff_t start = pos;
	ssize_t written = 0;
	int err;

	inode_lock(inode);
	err = generic_write_checks(iocb, from);
	if (err <= 0)
		goto out;

	while (iov_iter_count(from)) {
		size_t chunk = min_t(size_t, iov_iter_count(from), RAGE_WRITE_CHUNK);
		void *kbuf;
		struct rage_txn tx;

		kbuf = kvmalloc(chunk, GFP_KERNEL);
		if (!kbuf) {
			err = -ENOMEM;
			break;
		}
		if (copy_from_iter(kbuf, chunk, from) != chunk) {
			kvfree(kbuf);
			err = -EFAULT;
			break;
		}

		mutex_lock(&sbi->lock);
		err = rage_txn_begin(&tx, sbi);
		if (!err) {
			err = rage_file_write(&tx, sbi, inode, pos, kbuf, chunk);
			if (!err) {
				rage_write_inode_blk(&tx, sbi, inode->i_ino,
						     &RAGE_I(inode)->di);
				rage_write_super_blk(&tx, sbi);
				err = rage_txn_commit(&tx);
			} else {
				rage_txn_abort(&tx);
			}
		}
		mutex_unlock(&sbi->lock);
		kvfree(kbuf);
		if (err)
			break;

		pos += chunk;
		written += chunk;
	}

	if (written) {
		struct rage_inode *di = &RAGE_I(inode)->di;
		struct timespec64 ts = current_time(inode);

		inode->i_size = le64_to_cpu(di->size);
		inode->i_blocks = le64_to_cpu(di->blocks) * (RAGE_BLOCK_SIZE / 512);
		inode_set_mtime_to_ts(inode, ts);
		inode_set_ctime_to_ts(inode, ts);

		/* drop stale cached pages so the next read hits the disk */
		invalidate_inode_pages2_range(inode->i_mapping,
					      start >> PAGE_SHIFT,
					      (pos - 1) >> PAGE_SHIFT);
	}
	if (written)
		err = written;
out:
	inode_unlock(inode);
	return err;
}

int rage_fsync(struct file *file, loff_t start, loff_t end, int datasync)
{
	struct inode *inode = file_inode(file);
	struct rage_sb_info *sbi = RAGE_SB(inode->i_sb);
	int ret;

	/* writes are already durable; flush any stray dirty buffers/inode */
	ret = file_write_and_wait_range(file, start, end);
	if (ret)
		return ret;
	mutex_lock(&sbi->lock);
	ret = sync_blockdev(sbi->sb->s_bdev);
	mutex_unlock(&sbi->lock);
	return ret;
}

const struct file_operations rage_file_ops = {
	.owner		= THIS_MODULE,
	.llseek		= generic_file_llseek,
	.read_iter	= generic_file_read_iter,
	.write_iter	= rage_write_iter,
	.mmap		= generic_file_mmap,
	.fsync		= rage_fsync,
	.open		= generic_file_open,
};

/* truncate / chmod / chown / utimes — all journaled */
int rage_setattr(struct mnt_idmap *idmap, struct dentry *dentry, struct iattr *attr)
{
	struct inode *inode = d_inode(dentry);
	struct rage_sb_info *sbi = RAGE_SB(inode->i_sb);
	struct rage_inode *di = &RAGE_I(inode)->di;
	struct rage_txn tx;
	int err;

	err = setattr_prepare(idmap, dentry, attr);
	if (err)
		return err;

	if ((attr->ia_valid & ATTR_SIZE) && attr->ia_size != inode->i_size) {
		if (attr->ia_size > RAGE_MAX_BYTES)
			return -EFBIG;
		mutex_lock(&sbi->lock);
		err = rage_txn_begin(&tx, sbi);
		if (!err) {
			err = rage_truncate(&tx, sbi, inode, attr->ia_size);
			if (!err) {
				rage_write_inode_blk(&tx, sbi, inode->i_ino, di);
				rage_write_super_blk(&tx, sbi);
				err = rage_txn_commit(&tx);
			} else {
				rage_txn_abort(&tx);
			}
		}
		mutex_unlock(&sbi->lock);
		if (err)
			return err;
		inode->i_size = le64_to_cpu(di->size);
		inode->i_blocks = le64_to_cpu(di->blocks) * (RAGE_BLOCK_SIZE / 512);
	}

	if (attr->ia_valid & (ATTR_MODE | ATTR_UID | ATTR_GID |
			      ATTR_ATIME | ATTR_MTIME | ATTR_CTIME)) {
		if (attr->ia_valid & ATTR_MODE) {
			inode->i_mode = attr->ia_mode;
			di->mode = cpu_to_le16(attr->ia_mode);
		}
		if (attr->ia_valid & ATTR_UID) {
			inode->i_uid = attr->ia_uid;
			di->uid = cpu_to_le32(from_kuid(&init_user_ns, attr->ia_uid));
		}
		if (attr->ia_valid & ATTR_GID) {
			inode->i_gid = attr->ia_gid;
			di->gid = cpu_to_le32(from_kgid(&init_user_ns, attr->ia_gid));
		}
		if (attr->ia_valid & (ATTR_ATIME | ATTR_MTIME | ATTR_CTIME) ||
		    (attr->ia_valid & (ATTR_MODE | ATTR_UID | ATTR_GID))) {
			struct timespec64 now = current_time(inode);

			if (attr->ia_valid & ATTR_ATIME) {
				inode_set_atime_to_ts(inode, attr->ia_atime);
				di->atime = cpu_to_le64(attr->ia_atime.tv_sec);
			}
			if (attr->ia_valid & ATTR_MTIME) {
				inode_set_mtime_to_ts(inode, attr->ia_mtime);
				di->mtime = cpu_to_le64(attr->ia_mtime.tv_sec);
			}
			di->ctime = cpu_to_le64(now.tv_sec);
			inode_set_ctime_to_ts(inode, now);
		}

		mutex_lock(&sbi->lock);
		err = rage_txn_begin(&tx, sbi);
		if (!err) {
			rage_write_inode_blk(&tx, sbi, inode->i_ino, di);
			rage_write_super_blk(&tx, sbi);
			err = rage_txn_commit(&tx);
		} else {
			rage_txn_abort(&tx);
		}
		mutex_unlock(&sbi->lock);
	}
	return err;
}

const struct inode_operations rage_file_inode_ops = {
	.setattr	= rage_setattr,
};
