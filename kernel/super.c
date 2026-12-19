// SPDX-License-Identifier: GPL-2.0 -*-
/*
 * RAGEFS superblock + mount path.
 * mount: mount -t ragefs /dev/loopX /mnt/point
 */
#include <linux/module.h>
#include <linux/fs.h>
#include <linux/fs_context.h>
#include <linux/slab.h>
#include <linux/stat.h>
#include <linux/blkdev.h>
#include <linux/build_bug.h>
#include <linux/delay.h>

#include "rage.h"

static struct kmem_cache *rage_inode_cachep;

static struct inode *rage_alloc_inode(struct super_block *sb)
{
	struct rage_inode_info *ri;

	ri = alloc_inode_sb(sb, rage_inode_cachep, GFP_KERNEL);
	if (!ri)
		return NULL;
	memset(&ri->di, 0, sizeof(ri->di));
	return &ri->vfs_inode;
}

static void rage_free_inode(struct inode *inode)
{
	kmem_cache_free(rage_inode_cachep, RAGE_I(inode));
}

static void rage_evict_inode(struct inode *inode)
{
	truncate_inode_pages_final(inode->i_mapping);
	clear_inode(inode);
}

/* writes are write-through: nothing sits dirty, but flush strays anyway */
static int rage_sync_fs(struct super_block *sb, int wait)
{
	if (!wait)
		return 0;
	return sync_blockdev(sb->s_bdev);
}

static int rage_statfs(struct dentry *dentry, struct kstatfs *buf)
{
	struct rage_sb_info *sbi = RAGE_SB(dentry->d_sb);

	buf->f_type = RAGE_S_MAGIC;
	buf->f_bsize = RAGE_BLOCK_SIZE;
	buf->f_blocks = le64_to_cpu(sbi->raw.total_blocks);
	buf->f_bfree = le64_to_cpu(sbi->raw.free_blocks);
	buf->f_bavail = le64_to_cpu(sbi->raw.free_blocks);
	buf->f_files = le32_to_cpu(sbi->raw.inode_count);
	buf->f_ffree = le64_to_cpu(sbi->raw.free_inodes);
	buf->f_namelen = RAGE_MAX_NAME;
	return 0;
}

static int rage_write_inode(struct inode *inode, struct writeback_control *wbc)
{
	struct rage_sb_info *sbi = RAGE_SB(inode->i_sb);
	int ret = 0;

	/* ops persist their own inodes inside their transactions; this is a
	 * safety net for anything VFS dirtied behind our back (atime etc).
	 * trylock: never deadlock against a commit holding the lock. */
	if (!mutex_trylock(&sbi->lock))
		return 0;
	{
		struct rage_txn tx;

		if (rage_txn_begin(&tx, sbi) == 0) {
			rage_write_inode_blk(&tx, sbi, inode->i_ino,
					     &RAGE_I(inode)->di);
			rage_write_super_blk(&tx, sbi);
			ret = rage_txn_commit(&tx);
		} else {
			ret = -EIO;
		}
	}
	mutex_unlock(&sbi->lock);
	return ret;
}

static void rage_put_super(struct super_block *sb)
{
	struct rage_sb_info *sbi = RAGE_SB(sb);

	if (sbi) {
		mutex_lock(&sbi->lock);
		{
			struct rage_txn tx;

			sbi->raw.last_unmount = cpu_to_le64(ktime_get_real_seconds());
			if (rage_txn_begin(&tx, sbi) == 0) {
				sbi->raw.state = cpu_to_le32(RAGE_STATE_CLEAN);
				rage_write_super_blk(&tx, sbi);
				rage_txn_commit(&tx);
			} else {
				rage_txn_abort(&tx);
			}
		}
		mutex_unlock(&sbi->lock);
		kfree(sbi);
		sb->s_fs_info = NULL;
	}
}

static const struct super_operations rage_sops = {
	.alloc_inode	= rage_alloc_inode,
	.free_inode	= rage_free_inode,
	.evict_inode	= rage_evict_inode,
	.write_inode	= rage_write_inode,
	.put_super	= rage_put_super,
	.sync_fs	= rage_sync_fs,
	.statfs		= rage_statfs,
};

static int rage_fill_super(struct super_block *sb, struct fs_context *fc)
{
	struct rage_sb_info *sbi;
	struct buffer_head *bh;
	struct inode *root;
	int err = 0;

	/* breadcrumbs: the busy-grabber unit tails dmesg — the LAST line
	 * printed before the machine wedges names the deadlock site. */
	pr_info("ragefs: fill entry\n");
	msleep(1000); /* BISECTION3: stage for grabber */
	pr_info("ragefs: fill entry awake\n");
	if (!sb_set_blocksize(sb, RAGE_BLOCK_SIZE)) {
		pr_err("ragefs: cannot set blocksize %d\n", RAGE_BLOCK_SIZE);
		return -EINVAL;
	}
	pr_info("ragefs: fill blocksize ok\n");
	msleep(1000); /* BISECTION3: stage for grabber */
	pr_info("ragefs: fill blocksize awake\n");

	bh = sb_bread(sb, 0);
	if (!bh)
		return -EIO;
	if (memcmp(bh->b_data, RAGE_MAGIC, 8) != 0) {
		pr_err("ragefs: not a ragefs volume (bad magic)\n");
		brelse(bh);
		return -EINVAL;
	}
	pr_info("ragefs: fill superblock read\n");
	msleep(1000); /* BISECTION3: stage for grabber */
	pr_info("ragefs: fill superblock awake\n");

	sbi = kzalloc(sizeof(*sbi), GFP_KERNEL);
	if (!sbi) {
		brelse(bh);
		return -ENOMEM;
	}
	memcpy(&sbi->raw, bh->b_data, sizeof(sbi->raw));
	brelse(bh);

	if (le32_to_cpu(sbi->raw.version) != RAGE_VERSION ||
	    le32_to_cpu(sbi->raw.block_size) != RAGE_BLOCK_SIZE) {
		pr_err("ragefs: unsupported format version %u (block size %u)\n",
		       le32_to_cpu(sbi->raw.version),
		       le32_to_cpu(sbi->raw.block_size));
		err = -EINVAL;
		goto out_sbi;
	}

	sbi->sb = sb;
	mutex_init(&sbi->lock);
	sb->s_fs_info = sbi;
	sb->s_op = &rage_sops;
	sb->s_magic = RAGE_S_MAGIC;
	sb->s_time_gran = 1;
	sb->s_maxbytes = RAGE_MAX_BYTES;
	/* writes are journaled synchronously; atime would only add noise */
	sb->s_flags |= SB_NOATIME | SB_NODIRATIME;

	if (le32_to_cpu(sbi->raw.state) == RAGE_STATE_DIRTY) {
		int applied;

		mutex_lock(&sbi->lock);
		applied = rage_journal_replay(sb);
		mutex_unlock(&sbi->lock);
		if (applied < 0) {
			pr_err("ragefs: journal replay failed (%d)\n", applied);
			err = applied;
			goto out_sbi;
		}
		pr_info("ragefs: journal replay applied %d block(s) after crash\n",
			applied);
	}

	root = rage_iget(sb, le32_to_cpu(sbi->raw.root_ino));
	if (IS_ERR(root)) {
		err = PTR_ERR(root);
		goto out_sbi;
	}
	pr_info("ragefs: fill root iget done\n");
	msleep(1000); /* BISECTION3: stage for grabber */
	pr_info("ragefs: fill iget awake\n");
	sb->s_root = d_make_root(root);
	if (!sb->s_root) {
		err = -ENOMEM;
		goto out_sbi;
	}
	pr_info("ragefs: fill root dentry done\n");
	msleep(1000); /* BISECTION3: stage for grabber */
	pr_info("ragefs: fill dentry awake\n");

	/* mount bookkeeping — RESTORED for bisection step 2: the txn runs again
	 * in fill_super, but journal.c has its sync_blockdev calls stripped.
	 * if this + t3 survive, the lockup lives in those syncs. */
	mutex_lock(&sbi->lock);
	pr_info("ragefs: fill bookkeeping txn start\n");
	msleep(1000); /* BISECTION3: stage for grabber */
	pr_info("ragefs: fill txn start awake\n");
	{
		struct rage_txn tx;

		if (rage_txn_begin(&tx, sbi) == 0) {
			sbi->raw.mount_count =
				cpu_to_le32(le32_to_cpu(sbi->raw.mount_count) + 1);
			sbi->raw.last_mount = cpu_to_le64(ktime_get_real_seconds());
			rage_write_super_blk(&tx, sbi);
			pr_info("ragefs: fill bookkeeping commit\n");
			msleep(1000); /* BISECTION3: stage for grabber */
			pr_info("ragefs: fill txn entering commit awake\n");
			msleep(1000); /* BISECTION7: grabber posts "awake" during
				       * this sleep — closes the ~1ms blind window
				       * between the awake print and txn_commit */
			pr_info("ragefs: fill txn commit starting\n");
			msleep(1000); /* BISECTION8: grabber posts "starting" during
				       * this sleep — if the freeze is AFTER it, the
				       * freeze is provably inside rage_txn_commit */
			rage_txn_commit(&tx);
			pr_info("ragefs: fill bookkeeping committed\n");
			msleep(1000); /* BISECTION3: stage for grabber */
			pr_info("ragefs: fill txn committed awake\n");
		} else {
			rage_txn_abort(&tx);
		}
	}
	mutex_unlock(&sbi->lock);
	pr_info("ragefs: fill done\n");

	pr_info("ragefs: mounted, %llu blocks (%llu free), %u inodes\n",
		le64_to_cpu(sbi->raw.total_blocks),
		le64_to_cpu(sbi->raw.free_blocks),
		le32_to_cpu(sbi->raw.inode_count));
	return 0;

out_sbi:
	kfree(sbi);
	sb->s_fs_info = NULL;
	return err;
}

static int rage_get_tree(struct fs_context *fc)
{
	pr_info("ragefs: get_tree entry\n");
	return get_tree_bdev(fc, rage_fill_super);
}

static const struct fs_context_operations rage_fc_ops = {
	.get_tree	= rage_get_tree,
};

static int rage_init_fs_context(struct fs_context *fc)
{
	fc->ops = &rage_fc_ops;
	return 0;
}

static struct file_system_type rage_fs_type = {
	.owner		= THIS_MODULE,
	.name		= "ragefs",
	.init_fs_context = rage_init_fs_context,
	.kill_sb	= kill_block_super,
};
MODULE_ALIAS_FS("ragefs");

static void rage_inode_init_once(void *p)
{
	struct rage_inode_info *ri = p;

	inode_init_once(&ri->vfs_inode);
}

static int __init rage_init(void)
{
	int ret;

	BUILD_BUG_ON(sizeof(struct rage_super) != 2000);
	BUILD_BUG_ON(sizeof(struct rage_inode) != RAGE_INODE_SIZE);
	BUILD_BUG_ON(sizeof(struct rage_dirent) != RAGE_DIRENT_SIZE);
	BUILD_BUG_ON(sizeof(struct rage_journal_hdr) != RAGE_BLOCK_SIZE);

	rage_inode_cachep = kmem_cache_create("ragefs_inode_cache",
					      sizeof(struct rage_inode_info),
					      0, 0, rage_inode_init_once);
	if (!rage_inode_cachep)
		return -ENOMEM;

	ret = register_filesystem(&rage_fs_type);
	if (ret) {
		kmem_cache_destroy(rage_inode_cachep);
		return ret;
	}
	pr_info("ragefs: loaded — resilient archive for guaranteed existence\n");
	return 0;
}

static void __exit rage_exit(void)
{
	unregister_filesystem(&rage_fs_type);
	kmem_cache_destroy(rage_inode_cachep);
}

module_init(rage_init);
module_exit(rage_exit);

MODULE_LICENSE("GPL");
MODULE_AUTHOR("iluxz");
MODULE_DESCRIPTION("RAGEFS — journaled filesystem with its own on-disk format");
