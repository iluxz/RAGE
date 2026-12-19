// SPDX-License-Identifier: GPL-2.0 -*-
/*
 * RAGEFS directories + namespace ops.
 * dirents are fixed 256-byte records,16 per block, never straddling a
 * block boundary (256 divides 4096), so every dirent touches one block.
 */
#include <linux/namei.h>

#include "rage.h"

/* read dirent slot `idx` of a directory. caller holds sbi->lock. */
static int dir_slot(struct super_block *sb, struct rage_inode *di, __u64 idx,
		    struct rage_dirent *out)
{
	__u64 byte = idx * RAGE_DIRENT_SIZE;
	__u32 lb = byte / RAGE_BLOCK_SIZE;
	__u32 off = byte % RAGE_BLOCK_SIZE;
	__u32 phys = rage_bmap_ro(sb, di, lb);
	struct buffer_head *bh;

	if (phys == 0)
		return -ENOENT;
	bh = sb_bread(sb, phys);
	if (!bh)
		return -EIO;
	memcpy(out, bh->b_data + off, sizeof(*out));
	brelse(bh);
	return 0;
}

/* find a child dirent by name. returns its ino or 0. caller holds sbi->lock. */
int rage_dir_find(struct super_block *sb, struct inode *dir, const char *name,
		  int namelen, __u32 *ino_out)
{
	struct rage_inode *di = &RAGE_I(dir)->di;
	__u64 nslots = le64_to_cpu(di->size) / RAGE_DIRENT_SIZE;
	__u64 i;

	for (i = 0; i < nslots; i++) {
		struct rage_dirent d;
		__u16 nl;
		int ret;

		ret = dir_slot(sb, di, i, &d);
		if (ret == -ENOENT)
			continue;	/* sparse hole — skip */
		if (ret)
			return ret;
		if (le32_to_cpu(d.ino) == 0)
			continue;
		nl = le16_to_cpu(d.name_len);
		if (nl > RAGE_MAX_NAME)
			nl = RAGE_MAX_NAME;
		if (nl == namelen && memcmp(d.name, name, namelen) == 0) {
			*ino_out = le32_to_cpu(d.ino);
			return 0;
		}
	}
	return -ENOENT;
}

/* append a dirent to a directory. caller holds sbi->lock. */
int rage_dir_append(struct rage_txn *tx, struct rage_sb_info *sbi, struct inode *dir,
		    __u32 ino, const char *name, __u16 file_type)
{
	struct rage_inode *di = &RAGE_I(dir)->di;
	__u64 off = le64_to_cpu(di->size);
	__u32 lb = off / RAGE_BLOCK_SIZE;
	__u32 in_off = off % RAGE_BLOCK_SIZE;
	__u32 phys;
	struct rage_dirent d;
	struct buffer_head *bh;
	size_t nl;
	int ret;

	nl = strnlen(name, RAGE_MAX_NAME);
	if (nl == 0)
		return -EINVAL;

	ret = rage_bmap_alloc(tx, sbi, di, lb, &phys);
	if (ret)
		return ret;

	memset(&d, 0, sizeof(d));
	d.ino = cpu_to_le32(ino);
	d.file_type = cpu_to_le16(file_type);
	memcpy(d.name, name, nl);
	d.name_len = cpu_to_le16(nl);

	bh = rage_tx_bread(tx, sbi->sb, phys);
	if (!bh)
		return -EIO;
	memcpy(bh->b_data + in_off, &d, RAGE_DIRENT_SIZE);
	rage_txn_write(tx, phys, bh->b_data);
	brelse(bh);

	di->size = cpu_to_le64(off + RAGE_DIRENT_SIZE);
	di->mtime = cpu_to_le64(ktime_get_real_seconds());
	di->ctime = di->mtime;
	return 0;
}

/* remove a dirent by name (marks ino=0, keeps layout stable) */
int rage_dir_remove(struct rage_txn *tx, struct rage_sb_info *sbi, struct inode *dir,
		    const char *name, int namelen)
{
	struct rage_inode *di = &RAGE_I(dir)->di;
	__u64 nslots = le64_to_cpu(di->size) / RAGE_DIRENT_SIZE;
	__u64 i;

	for (i = 0; i < nslots; i++) {
		__u64 byte = i * RAGE_DIRENT_SIZE;
		__u32 lb = byte / RAGE_BLOCK_SIZE;
		__u32 in_off = byte % RAGE_BLOCK_SIZE;
		__u32 phys = rage_bmap_ro(sbi->sb, di, lb);
		struct buffer_head *bh;
		struct rage_dirent *d;
		__u16 nl;

		if (phys == 0)
			continue;
		bh = rage_tx_bread(tx, sbi->sb, phys);
		if (!bh)
			return -EIO;
		d = (struct rage_dirent *)(bh->b_data + in_off);
		nl = le16_to_cpu(d->name_len);
		if (nl > RAGE_MAX_NAME)
			nl = RAGE_MAX_NAME;
		if (le32_to_cpu(d->ino) != 0 && nl == namelen &&
		    memcmp(d->name, name, namelen) == 0) {
			memset(d, 0, sizeof(*d));
			rage_txn_write(tx, phys, bh->b_data);
			brelse(bh);
			di->mtime = cpu_to_le64(ktime_get_real_seconds());
			di->ctime = di->mtime;
			return 0;
		}
		brelse(bh);
	}
	return -ENOENT;
}

/* does a directory contain anything besides . and .. ? */
int rage_dir_is_empty(struct super_block *sb, struct inode *dir)
{
	struct rage_inode *di = &RAGE_I(dir)->di;
	__u64 nslots = le64_to_cpu(di->size) / RAGE_DIRENT_SIZE;
	__u64 i;

	for (i = 0; i < nslots; i++) {
		struct rage_dirent d;
		__u16 nl;
		int ret;

		ret = dir_slot(sb, di, i, &d);
		if (ret == -ENOENT)
			continue;
		if (ret)
			return ret;
		if (le32_to_cpu(d.ino) == 0)
			continue;
		nl = le16_to_cpu(d.name_len);
		if (nl > RAGE_MAX_NAME)
			nl = RAGE_MAX_NAME;
		if (nl == 1 && d.name[0] == '.')
			continue;
		if (nl == 2 && d.name[0] == '.' && d.name[1] == '.')
			continue;
		return -ENOTEMPTY;
	}
	return 0;
}

/* ───────────────────────── vfs ops ───────────────────────── */

static struct dentry *rage_lookup(struct inode *dir, struct dentry *dentry,
				  unsigned int flags)
{
	struct rage_sb_info *sbi = RAGE_SB(dir->i_sb);
	struct inode *child = NULL;
	__u32 ino = 0;
	int ret;

	if (dentry->d_name.len > RAGE_MAX_NAME)
		return ERR_PTR(-ENAMETOOLONG);

	mutex_lock(&sbi->lock);
	ret = rage_dir_find(dir->i_sb, dir, dentry->d_name.name,
			    dentry->d_name.len, &ino);
	mutex_unlock(&sbi->lock);
	if (ret == -ENOENT)
		return NULL;	/* negative dentry */
	if (ret)
		return ERR_PTR(ret);

	child = rage_iget(dir->i_sb, ino);
	if (IS_ERR(child))
		return ERR_CAST(child);
	if (S_ISDIR(child->i_mode))
		return d_splice_alias(child, dentry);
	d_add(dentry, child);
	return NULL;
}

static int rage_iterate(struct file *file, struct dir_context *ctx)
{
	struct inode *inode = file_inode(file);
	struct rage_sb_info *sbi = RAGE_SB(inode->i_sb);
	struct rage_inode *di = &RAGE_I(inode)->di;
	__u64 nslots = le64_to_cpu(di->size) / RAGE_DIRENT_SIZE;
	int ret = 0;

	mutex_lock(&sbi->lock);
	while (ctx->pos < nslots) {
		struct rage_dirent d;
		__u32 ino;
		__u16 nl;
		unsigned int dtype;

		ret = dir_slot(inode->i_sb, di, ctx->pos, &d);
		if (ret == -ENOENT) {
			ctx->pos++;
			continue;
		}
		if (ret)
			break;
		ino = le32_to_cpu(d.ino);
		ctx->pos++;
		if (ino == 0)
			continue;
		nl = le16_to_cpu(d.name_len);
		if (nl > RAGE_MAX_NAME)
			nl = RAGE_MAX_NAME;
		dtype = fs_umode_to_dtype(le16_to_cpu(d.file_type));
		if (!dir_emit(ctx, (const char *)d.name, nl, ino, dtype))
			break;
	}
	mutex_unlock(&sbi->lock);
	return ret < 0 ? ret : 0;
}

const struct file_operations rage_dir_ops = {
	.owner		= THIS_MODULE,
	.llseek		= generic_file_llseek,
	.read		= generic_read_dir,
	.iterate_shared	= rage_iterate,
	.fsync		= rage_fsync,
};

/* create an empty file. VFS holds the parent's inode lock. */
static int rage_create(struct mnt_idmap *idmap, struct inode *dir,
		       struct dentry *dentry, umode_t mode, bool excl)
{
	struct rage_sb_info *sbi = RAGE_SB(dir->i_sb);
	struct rage_txn tx;
	struct inode *inode;
	__u32 ino;
	int err;

	if (dentry->d_name.len > RAGE_MAX_NAME)
		return -ENAMETOOLONG;

	mutex_lock(&sbi->lock);
	err = rage_txn_begin(&tx, sbi);
	if (err)
		goto out_unlock;

	err = rage_alloc_inode_no(&tx, sbi, &ino);
	if (err)
		goto out_abort;

	{
		struct rage_inode di;

		memset(&di, 0, sizeof(di));
		di.mode = cpu_to_le16(S_IFREG | (mode & 07777));
		di.nlink = cpu_to_le16(1);
		di.uid = cpu_to_le32(from_kuid(&init_user_ns, current_fsuid()));
		di.gid = cpu_to_le32(from_kgid(&init_user_ns, current_fsgid()));
		di.ctime = cpu_to_le64(ktime_get_real_seconds());
		di.mtime = di.ctime;
		di.atime = di.ctime;
		rage_write_inode_blk(&tx, sbi, ino, &di);
	}

	err = rage_dir_append(&tx, sbi, dir, ino, dentry->d_name.name, S_IFREG);
	if (err)
		goto out_abort;
	rage_write_inode_blk(&tx, sbi, dir->i_ino, &RAGE_I(dir)->di);
	rage_write_super_blk(&tx, sbi);
	err = rage_txn_commit(&tx);
	if (err)
		goto out_unlock;
	mutex_unlock(&sbi->lock);

	inode = rage_iget(dir->i_sb, ino);
	if (IS_ERR(inode))
		return PTR_ERR(inode);
	d_instantiate(dentry, inode);
	return 0;

out_abort:
	rage_txn_abort(&tx);
out_unlock:
	mutex_unlock(&sbi->lock);
	return err;
}

static struct dentry *rage_mkdir(struct mnt_idmap *idmap, struct inode *dir,
				 struct dentry *dentry, umode_t mode)
{
	struct rage_sb_info *sbi = RAGE_SB(dir->i_sb);
	struct rage_txn tx;
	struct inode *inode;
	__u32 ino;
	int err;

	if (dentry->d_name.len > RAGE_MAX_NAME)
		return ERR_PTR(-ENAMETOOLONG);

	mutex_lock(&sbi->lock);
	err = rage_txn_begin(&tx, sbi);
	if (err)
		goto out_unlock;

	err = rage_alloc_inode_no(&tx, sbi, &ino);
	if (err)
		goto out_abort;

	{
		struct rage_inode di;
		__u64 blk;

		memset(&di, 0, sizeof(di));
		di.mode = cpu_to_le16(S_IFDIR | (mode & 07777));
		di.nlink = cpu_to_le16(2);
		di.uid = cpu_to_le32(from_kuid(&init_user_ns, current_fsuid()));
		di.gid = cpu_to_le32(from_kgid(&init_user_ns, current_fsgid()));
		di.ctime = cpu_to_le64(ktime_get_real_seconds());
		di.mtime = di.ctime;
		di.atime = di.ctime;

		/* first data block holds . and .. */
		err = rage_alloc_block(&tx, sbi, &blk);
		if (err)
			goto out_abort;
		di.direct[0] = cpu_to_le32(blk);
		di.blocks = cpu_to_le32(1);
		di.size = cpu_to_le64(RAGE_DIRENT_SIZE * 2);
		rage_write_inode_blk(&tx, sbi, ino, &di);

		/* write . and .. */
		{
			struct rage_dirent d;
			struct buffer_head *bh = rage_tx_bread(&tx, sbi->sb, blk);

			if (!bh) {
				err = -EIO;
				goto out_abort;
			}
			memset(&d, 0, sizeof(d));
			d.ino = cpu_to_le32(ino);
			d.file_type = cpu_to_le16(S_IFDIR);
			d.name[0] = '.';
			d.name_len = cpu_to_le16(1);
			memcpy(bh->b_data, &d, RAGE_DIRENT_SIZE);
			d.ino = cpu_to_le32(dir->i_ino);
			d.name[0] = '.';
			d.name[1] = '.';
			d.name_len = cpu_to_le16(2);
			memcpy(bh->b_data + RAGE_DIRENT_SIZE, &d, RAGE_DIRENT_SIZE);
			rage_txn_write(&tx, blk, bh->b_data);
			brelse(bh);
		}
	}

	/* link from parent */
	err = rage_dir_append(&tx, sbi, dir, ino, dentry->d_name.name, S_IFDIR);
	if (err)
		goto out_abort;
	RAGE_I(dir)->di.nlink = cpu_to_le16(le16_to_cpu(RAGE_I(dir)->di.nlink) + 1);
	rage_write_inode_blk(&tx, sbi, dir->i_ino, &RAGE_I(dir)->di);
	rage_write_super_blk(&tx, sbi);
	err = rage_txn_commit(&tx);
	if (err)
		goto out_unlock;
	mutex_unlock(&sbi->lock);

	inode = rage_iget(dir->i_sb, ino);
	if (IS_ERR(inode))
		return ERR_CAST(inode);
	d_instantiate(dentry, inode);
	return NULL;	/* vfs keeps the dentry we instantiated */

out_abort:
	rage_txn_abort(&tx);
out_unlock:
	mutex_unlock(&sbi->lock);
	return ERR_PTR(err);
}

static int rage_unlink(struct inode *dir, struct dentry *dentry)
{
	struct rage_sb_info *sbi = RAGE_SB(dir->i_sb);
	struct inode *inode = d_inode(dentry);
	struct rage_txn tx;
	int err;

	mutex_lock(&sbi->lock);
	err = rage_txn_begin(&tx, sbi);
	if (err)
		goto out_unlock;

	err = rage_truncate(&tx, sbi, inode, 0);
	if (err)
		goto out_abort;
	err = rage_dir_remove(&tx, sbi, dir, dentry->d_name.name,
			      dentry->d_name.len);
	if (err)
		goto out_abort;
	rage_write_inode_blk(&tx, sbi, dir->i_ino, &RAGE_I(dir)->di);
	rage_free_inode_no(&tx, sbi, inode->i_ino);
	rage_write_super_blk(&tx, sbi);
	err = rage_txn_commit(&tx);
	if (err)
		goto out_unlock;
	mutex_unlock(&sbi->lock);

	/* the on-disk inode is gone; keep VFS consistent until last iput */
	set_nlink(inode, 0);
	return 0;

out_abort:
	rage_txn_abort(&tx);
out_unlock:
	mutex_unlock(&sbi->lock);
	return err;
}

static int rage_rmdir(struct inode *dir, struct dentry *dentry)
{
	struct rage_sb_info *sbi = RAGE_SB(dir->i_sb);
	struct inode *inode = d_inode(dentry);
	struct rage_txn tx;
	int err;

	if (inode->i_ino == RAGE_ROOT_INO)
		return -EPERM;

	mutex_lock(&sbi->lock);
	err = rage_dir_is_empty(dir->i_sb, inode);
	if (err)
		goto out_unlock;

	err = rage_txn_begin(&tx, sbi);
	if (err)
		goto out_unlock;

	err = rage_truncate(&tx, sbi, inode, 0);
	if (err)
		goto out_abort;
	err = rage_dir_remove(&tx, sbi, dir, dentry->d_name.name,
			      dentry->d_name.len);
	if (err)
		goto out_abort;
	RAGE_I(dir)->di.nlink = cpu_to_le16(le16_to_cpu(RAGE_I(dir)->di.nlink) - 1);
	rage_write_inode_blk(&tx, sbi, dir->i_ino, &RAGE_I(dir)->di);
	rage_free_inode_no(&tx, sbi, inode->i_ino);
	rage_write_super_blk(&tx, sbi);
	err = rage_txn_commit(&tx);
	if (err)
		goto out_unlock;
	mutex_unlock(&sbi->lock);

	set_nlink(inode, 0);
	return 0;

out_abort:
	rage_txn_abort(&tx);
out_unlock:
	mutex_unlock(&sbi->lock);
	return err;
}

/* files only for now — same scope as the fuse layer */
static int rage_rename(struct mnt_idmap *idmap, struct inode *old_dir,
		       struct dentry *old_dentry, struct inode *new_dir,
		       struct dentry *new_dentry, unsigned int flags)
{
	struct rage_sb_info *sbi = RAGE_SB(old_dir->i_sb);
	struct inode *old_inode = d_inode(old_dentry);
	struct rage_txn tx;
	int err;

	if (flags & (RENAME_NOREPLACE | RENAME_EXCHANGE | RENAME_WHITEOUT))
		return -EINVAL;
	if (S_ISDIR(old_inode->i_mode))
		return -EPERM;	/* directory rename unsupported */
	if (d_inode(new_dentry)) {
		/* replace an existing file */
		if (S_ISDIR(d_inode(new_dentry)->i_mode))
			return -EPERM;
	}

	mutex_lock(&sbi->lock);
	err = rage_txn_begin(&tx, sbi);
	if (err) {
		mutex_unlock(&sbi->lock);
		return err;
	}

	if (d_inode(new_dentry)) {
		err = rage_truncate(&tx, sbi, d_inode(new_dentry), 0);
		if (err)
			goto out_abort;
		err = rage_dir_remove(&tx, sbi, new_dir, new_dentry->d_name.name,
				      new_dentry->d_name.len);
		if (err)
			goto out_abort;
		rage_free_inode_no(&tx, sbi, d_inode(new_dentry)->i_ino);
		set_nlink(d_inode(new_dentry), 0);
	}

	err = rage_dir_remove(&tx, sbi, old_dir, old_dentry->d_name.name,
			      old_dentry->d_name.len);
	if (err)
		goto out_abort;
	err = rage_dir_append(&tx, sbi, new_dir, old_inode->i_ino,
			      new_dentry->d_name.name, S_IFREG);
	if (err)
		goto out_abort;
	rage_write_inode_blk(&tx, sbi, old_dir->i_ino, &RAGE_I(old_dir)->di);
	rage_write_inode_blk(&tx, sbi, new_dir->i_ino, &RAGE_I(new_dir)->di);
	/* DO NOT rewrite the replaced target's inode here: rage_free_inode_no
	 * already queued the zeroed slot above, and rage_txn_write collapses
	 * same-block records last-write-wins — re-writing the stale VFS di
	 * (mode still nonzero) resurrected the freed inode and drifted the
	 * free-inode counter vs a fresh recount (the "892 vs 886" WARN). */
	rage_write_super_blk(&tx, sbi);
	err = rage_txn_commit(&tx);
	mutex_unlock(&sbi->lock);
	return err;

out_abort:
	rage_txn_abort(&tx);
	mutex_unlock(&sbi->lock);
	return err;
}

const struct inode_operations rage_dir_inode_ops = {
	.lookup		= rage_lookup,
	.create		= rage_create,
	.mkdir		= rage_mkdir,
	.unlink		= rage_unlink,
	.rmdir		= rage_rmdir,
	.rename		= rage_rename,
	.setattr	= rage_setattr,
};
