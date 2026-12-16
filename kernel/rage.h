/* SPDX-License-Identifier: GPL-2.0 */
/*
 * RAGEFS — Resilient Archive for Guaranteed Existence.
 * on-disk format is owned by src/diskfs.rs; this header mirrors it byte for byte.
 *
 * layout (4 KiB blocks):
 *   block 0        superblock
 *   block 1..64    journal (redo log, circular)
 *   next M         block allocation bitmap
 *   next K         inode table
 *   rest           data blocks
 *
 * crash safety: every mutation goes through the journal first.
 * power dies mid-write -> replay on mount. the thing windows could never do.
 */
#ifndef RAGEFS_H
#define RAGEFS_H

#include <linux/fs.h>
#include <linux/mutex.h>
#include <linux/buffer_head.h>
#include <linux/types.h>
#include <linux/blkdev.h>	/* sync_blockdev */
#include <linux/statfs.h>	/* struct kstatfs (own header since 6.8) */
#include <linux/pagemap.h>	/* invalidate_inode_pages2_range */
#include <linux/module.h>	/* THIS_MODULE */
#include <linux/uidgid.h>	/* make_kuid / make_kgid */
#include <linux/user_namespace.h> /* init_user_ns */
#include <linux/timekeeping.h>	/* ktime_get_real_seconds */

#define RAGE_MAGIC		"RAGEFS1"	/* 8 bytes incl. NUL */
#define RAGE_JMAGIC		"RAGEJRN1"	/* exactly 8 bytes */
#define RAGE_BLOCK_SIZE		4096
#define RAGE_VERSION		1
#define RAGE_N_DIRECT		12
#define RAGE_INODE_SIZE		112		/* sizeof(struct rage_inode) */
#define RAGE_INODES_PER_BLOCK	(RAGE_BLOCK_SIZE / RAGE_INODE_SIZE)	/* 36 */
#define RAGE_DIRENT_SIZE	256
#define RAGE_DIRENTS_PER_BLOCK	(RAGE_BLOCK_SIZE / RAGE_DIRENT_SIZE)	/* 16 */
#define RAGE_MAX_NAME		248		/* name bytes that fit the on-disk dirent */
#define RAGE_ROOT_INO		1
#define RAGE_JOURNAL_BLOCKS	64
#define RAGE_J_BLOCK		2
#define RAGE_J_COMMIT		3
#define RAGE_STATE_CLEAN	0
#define RAGE_STATE_DIRTY	1
#define RAGE_TXN_MAX		64		/* records per transaction */
#define RAGE_WRITE_CHUNK	65536		/* write-through chunk (16 blocks) */
#define RAGE_S_MAGIC		0x52414745	/* 'RAGE' */
#define RAGE_MAX_BYTES		((loff_t)(RAGE_N_DIRECT + RAGE_BLOCK_SIZE / 4) * RAGE_BLOCK_SIZE)

/* on-disk superblock (fits in block 0). layout matches rust repr(C) exactly. */
struct rage_super {
	__u8	magic[8];
	__le32	version;
	__le32	block_size;
	__le64	total_blocks;
	__le32	journal_start;
	__le32	journal_blocks;
	__le32	bitmap_start;
	__le32	bitmap_blocks;
	__le32	inode_start;
	__le32	inode_blocks;
	__le32	inode_count;
	/* implicit 4-byte pad: next le64 needs 8-byte alignment */
	__le64	free_blocks;
	__le64	free_inodes;
	__le32	root_ino;
	__le32	mount_count;
	__le64	last_mount;
	__le64	last_unmount;
	__le32	state;			/* 0 = clean, 1 = dirty (needs replay) */
	__u8	_pad[1896];
} __attribute__((aligned(8)));

/* 112-byte on-disk inode (rust comment says 64, size_of says 112) */
struct rage_inode {
	__le16	mode;
	__le16	nlink;
	__le32	uid;
	__le32	gid;
	/* implicit 4-byte pad */
	__le64	size;
	__le64	atime;
	__le64	mtime;
	__le64	ctime;
	__le32	blocks;
	__le32	_pad;
	__le32	direct[RAGE_N_DIRECT];
	__le32	indirect;
	__u8	_pad2[4];
} __attribute__((aligned(8)));

/* 256-byte directory entry. rust's struct is 260 bytes but only the first
 * 256 are ever persisted (stride = DIRENT_SIZE), so name holds 248 bytes here. */
struct rage_dirent {
	__le32	ino;
	__le16	name_len;
	__le16	file_type;	/* S_IFDIR / S_IFREG bits, like rust */
	__u8	name[RAGE_MAX_NAME];
} __attribute__((packed));

/* journal header lives at block journal_start (whole 4096-byte block) */
struct rage_journal_hdr {
	__u8	magic[8];	/* RAGEJRN1 */
	__le32	head;		/* next slot index to write */
	__le32	tail;		/* oldest slot not yet reset */
	__le64	txid;		/* last issued transaction id */
	__le32	slots;		/* total slots available */
	__u8	_pad[4064];
} __attribute__((aligned(8)));

struct rage_sb_info {
	struct super_block	*sb;
	struct mutex		lock;	/* guards ALL disk access + journal */
	struct rage_super	raw;	/* cached superblock, source of truth */
};

static inline struct rage_sb_info *RAGE_SB(struct super_block *sb)
{
	return sb->s_fs_info;
}

struct rage_inode_info {
	struct inode		vfs_inode;
	struct rage_inode	di;	/* raw disk copy (le), truth for writeback */
};

static inline struct rage_inode_info *RAGE_I(struct inode *inode)
{
	return container_of(inode, struct rage_inode_info, vfs_inode);
}

/* journal record: one full block destined for `target` */
struct rage_rec {
	__u64	target;
	__u8	data[RAGE_BLOCK_SIZE];
};

struct rage_txn {
	struct rage_sb_info	*sbi;
	struct rage_journal_hdr	jh;
	__u64			txid;
	__u32			n;
	struct rage_rec		*rec;
	struct rage_super	raw_backup;	/* restored if the txn aborts */
};

/* journal.c */
int  rage_journal_replay(struct super_block *sb);
int  rage_txn_begin(struct rage_txn *tx, struct rage_sb_info *sbi);
int  rage_txn_write(struct rage_txn *tx, __u64 blk, const void *data);
struct buffer_head *rage_tx_bread(struct rage_txn *tx, struct super_block *sb, __u64 blk);
int  rage_txn_commit(struct rage_txn *tx);
void rage_txn_abort(struct rage_txn *tx);

/* super-side helpers used by every op (all assume sbi->lock is held) */
void rage_write_super_blk(struct rage_txn *tx, struct rage_sb_info *sbi);
void rage_write_inode_blk(struct rage_txn *tx, struct rage_sb_info *sbi, __u32 ino,
			  const struct rage_inode *di);

/* inode.c */
struct inode *rage_iget(struct super_block *sb, __u32 ino);
int  rage_read_inode_blk(struct super_block *sb, __u32 ino, struct rage_inode *out);
__u32 rage_bmap_ro(struct super_block *sb, struct rage_inode *di, __u32 lb);
int  rage_bmap_alloc(struct rage_txn *tx, struct rage_sb_info *sbi,
		     struct rage_inode *di, __u32 lb, __u32 *phys_out);
int  rage_alloc_block(struct rage_txn *tx, struct rage_sb_info *sbi, __u64 *out);
int  rage_free_block(struct rage_txn *tx, struct rage_sb_info *sbi, __u64 b);
int  rage_alloc_inode_no(struct rage_txn *tx, struct rage_sb_info *sbi, __u32 *out);
void rage_free_inode_no(struct rage_txn *tx, struct rage_sb_info *sbi, __u32 ino);
int  rage_file_write(struct rage_txn *tx, struct rage_sb_info *sbi, struct inode *inode,
		     loff_t pos, const void *data, size_t len);
int  rage_truncate(struct rage_txn *tx, struct rage_sb_info *sbi, struct inode *inode,
		   u64 new_size);

/* dir.c */
int  rage_dir_find(struct super_block *sb, struct inode *dir, const char *name,
		   int namelen, __u32 *ino_out);
int  rage_dir_append(struct rage_txn *tx, struct rage_sb_info *sbi, struct inode *dir,
		     __u32 ino, const char *name, __u16 file_type);
int  rage_dir_remove(struct rage_txn *tx, struct rage_sb_info *sbi, struct inode *dir,
		     const char *name, int namelen);
int  rage_dir_is_empty(struct super_block *sb, struct inode *dir);

/* inode.c */
int  rage_setattr(const struct mnt_idmap *idmap, struct dentry *dentry, struct iattr *attr);
int  rage_fsync(struct file *file, loff_t start, loff_t end, int datasync);

/* externs */
extern const struct inode_operations rage_dir_inode_ops;
extern const struct inode_operations rage_file_inode_ops;
extern const struct file_operations   rage_dir_ops;
extern const struct file_operations   rage_file_ops;
extern const struct address_space_operations rage_aops;

#endif /* RAGEFS_H */
