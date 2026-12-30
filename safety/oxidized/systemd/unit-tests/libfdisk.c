/* SPDX-License-Identifier: LGPL-2.1-or-later */
/* The driver of libfdisk for GUID partition tables, over sd-fdisk, for util-linux' own programs and tests. It is compiled in place of gpt.c, which is
 * still there and takes the same steps in memory first: it talks to the user, has the messages, and chooses what the user leaves open. But what a
 * program gets to see, whether something is an error, and what is on the disk afterwards is from ours, which is loaded from $SD_FDISK_INTERFACE.
 *
 * Without that variable the program ends as soon as it needs ours. Tests that pass nevertheless say nothing about it. */

#define fdisk_new_gpt_label original_new_gpt_label
#define fdisk_gpt_is_hybrid original_is_hybrid
#define fdisk_gpt_set_npartitions original_set_npartitions
#define fdisk_gpt_get_partition_attrs original_get_partition_attrs
#define fdisk_gpt_set_partition_attrs original_set_partition_attrs
#define fdisk_gpt_disable_relocation original_disable_relocation
#define fdisk_gpt_enable_minimize original_enable_minimize
#include "gpt-original.c"
#undef fdisk_new_gpt_label
#undef fdisk_gpt_is_hybrid
#undef fdisk_gpt_set_npartitions
#undef fdisk_gpt_get_partition_attrs
#undef fdisk_gpt_set_partition_attrs
#undef fdisk_gpt_disable_relocation
#undef fdisk_gpt_enable_minimize

#include <dlfcn.h>

/* As in crates/sd-fdisk/examples/fdisk_interface.rs. What is NULL or negative is not known. The strings are from malloc(). */
struct sd_partition {
	int64_t partno, start, size;
	char *type, *uuid, *name, *attrs;
	int size_explicit, partno_follow_default;
};

struct sd_table {
	int is_gpt;
	uint64_t first_lba, last_lba, nents, nparts;
};

static struct {
	void *(*open)(int fd, const char *name, int readonly, unsigned int sector_size);
	void (*close)(void *c);
	void (*table)(void *c, struct sd_table *t);
	char *(*id)(void *c);
	int (*create)(void *c);
	int (*set_id)(void *c, const char *id);
	int (*get)(void *c, size_t n, struct sd_partition *pa);
	int (*add)(void *c, const struct sd_partition *pa, size_t *n);
	int (*set)(void *c, size_t n, const struct sd_partition *pa);
	int (*del)(void *c, size_t n);
	int (*write)(void *c);
} sd;

struct label {
	struct fdisk_gpt_label theirs;
	void *ours;
};

/* Not by abort(), whose core dumps go to the journal of the machine. */
static void __attribute__((noreturn)) die(const char *what)
{
	fprintf(stderr, "sd-fdisk: %s\n", what);
	fflush(NULL);
	_exit(134);
}

static void load(void)
{
	const char *path = getenv("SD_FDISK_INTERFACE");
	void *lib;

	if (sd.open)
		return;
	if (!path)
		die("not there");
	lib = dlopen(path, RTLD_NOW | RTLD_LOCAL);
	if (!lib)
		die(dlerror());
#define FUNCTION(name) \
	do { \
		*(void **) &sd.name = dlsym(lib, "sd_fdisk_" #name); \
		if (!sd.name) \
			die(dlerror()); \
	} while (0)
	FUNCTION(close);
	FUNCTION(table);
	FUNCTION(id);
	FUNCTION(create);
	FUNCTION(set_id);
	FUNCTION(get);
	FUNCTION(add);
	FUNCTION(set);
	FUNCTION(del);
	FUNCTION(write);
	FUNCTION(open);
}

static struct label *label(struct fdisk_context *cxt)
{
	return (struct label *) cxt->label;
}

static void *ours(struct fdisk_context *cxt)
{
	struct label *lb = label(cxt);

	load();
	if (!lb->ours)
		lb->ours = sd.open(cxt->dev_fd, cxt->dev_path, cxt->readonly, cxt->user_log_sector);
	return lb->ours;
}

static struct sd_table table(struct fdisk_context *cxt)
{
	struct sd_table t = { 0 };

	if (ours(cxt))
		sd.table(ours(cxt), &t);
	return t;
}

static void close_ours(struct fdisk_label *lb)
{
	struct label *l = (struct label *) lb;

	if (l->ours)
		sd.close(l->ours);
	l->ours = NULL;
}

static void deinit(struct fdisk_label *lb)
{
	close_ours(lb);
	gpt_deinit(lb);
}

static void count(struct fdisk_context *cxt)
{
	struct sd_table t = table(cxt);

	cxt->label->nparts_max = t.nents;
	cxt->label->nparts_cur = t.nparts;
}

static int probe(struct fdisk_context *cxt)
{
	int r = gpt_probe_label(cxt);

	/* Every device gets here, and most have no such table. */
	if (!r && !getenv("SD_FDISK_INTERFACE"))
		return r;
	close_ours(cxt->label);
	if (table(cxt).is_gpt != (r == 1))
		die(r == 1 ? "found no table" : "found a table");
	if (r == 1)
		count(cxt);
	return r;
}

static int create(struct fdisk_context *cxt)
{
	int r = gpt_create_disklabel(cxt), q;
	struct sd_table t;

	close_ours(cxt->label);
	q = ours(cxt) ? sd.create(ours(cxt)) : -EINVAL;
	if (r < 0 || q < 0) {
		if (r >= 0 || q >= 0)
			die(q < 0 ? "refuses to make a table" : "makes a table");
		return q;
	}
	t = table(cxt);
	if (t.first_lba != le64_to_cpu(label(cxt)->theirs.pheader->first_usable_lba) ||
	    t.last_lba != le64_to_cpu(label(cxt)->theirs.pheader->last_usable_lba) ||
	    t.nents != le32_to_cpu(label(cxt)->theirs.pheader->npartition_entries))
		die("has no tables of another size");
	/* A script can say which UUID it has. */
	if (cxt->script && fdisk_script_get_header(cxt->script, "label-id")) {
		char *id = gpt_get_header_id(label(cxt)->theirs.pheader);

		r = sd.set_id(ours(cxt), id);
		free(id);
		if (r < 0)
			return r;
	}
	count(cxt);
	return 0;
}

static int set_id(struct fdisk_context *cxt, const char *str)
{
	int r = gpt_set_disklabel_id(cxt, str);
	char *id;

	if (r)
		return r;
	id = gpt_get_header_id(label(cxt)->theirs.pheader);
	r = sd.set_id(ours(cxt), str ? str : id);
	free(id);
	return r;
}

static int get_item(struct fdisk_context *cxt, struct fdisk_labelitem *item)
{
	struct sd_table t = table(cxt);
	int r = gpt_get_disklabel_item(cxt, item);

	switch (item->id) {
	case GPT_LABELITEM_ID:
		free(item->data.str);
		item->data.str = sd.id(ours(cxt));
		break;
	case GPT_LABELITEM_FIRSTLBA:
		item->data.num64 = t.first_lba;
		break;
	case GPT_LABELITEM_LASTLBA:
		item->data.num64 = t.last_lba;
		break;
	case GPT_LABELITEM_ENTRIESALLOC:
		item->data.num64 = t.nents;
		break;
	}
	return r;
}

static int get_part(struct fdisk_context *cxt, size_t n, struct fdisk_partition *pa)
{
	struct sd_partition p = { 0 };
	int r = sd.get(ours(cxt), n, &p);

	if (r < 0)
		return r;
	pa->used = r;
	if (!r)
		return 0;
	pa->start = p.start;
	pa->size = p.size;
	pa->type = fdisk_label_get_parttype_from_string(cxt->label, p.type);
	if (!pa->type)
		pa->type = fdisk_new_unknown_parttype(0, p.type);
	free(p.type);
	pa->uuid = p.uuid;
	pa->name = p.name;
	pa->attrs = p.attrs;
	return 0;
}

static struct sd_partition convert(struct fdisk_partition *pa)
{
	struct sd_partition p = { .partno = -1, .start = -1, .size = -1 };

	if (!pa)
		return p;
	if (fdisk_partition_has_partno(pa))
		p.partno = pa->partno;
	if (fdisk_partition_has_start(pa))
		p.start = pa->start;
	if (fdisk_partition_has_size(pa))
		p.size = pa->size;
	p.type = pa->type ? pa->type->typestr : NULL;
	p.uuid = pa->uuid;
	p.name = pa->name;
	p.attrs = pa->attrs;
	p.size_explicit = pa->size_explicit;
	p.partno_follow_default = pa->partno_follow_default;
	return p;
}

static int add_part(struct fdisk_context *cxt, struct fdisk_partition *pa, size_t *partno)
{
	struct sd_partition p = convert(pa);
	size_t n = 0, m = 0;
	int r, q;

	if (pa && pa->start_follow_default)
		p.start = -1;
	if (pa && pa->end_follow_default)
		p.size = -1;
	r = gpt_add_partition(cxt, pa, &n);
	if (r == 0) {
		struct gpt_entry *e = gpt_get_entry(&label(cxt)->theirs, n);

		/* What nobody has said is answered by the user or by gpt.c. systemd-repart always says it. */
		if (p.start < 0)
			p.start = gpt_partition_start(e);
		if (p.size < 0) {
			p.size = gpt_partition_size(e);
			p.size_explicit = 1;
		}
		if (p.partno < 0 && !p.partno_follow_default)
			p.partno = n;
	} else if (p.start < 0 || p.size < 0)
		return r;

	q = sd.add(ours(cxt), &p, &m);
	if (r != 0 && q == 0)
		die("adds a partition");
	if (q == 0 && m != n)
		die("gives the partition another number");
	if (q == 0 && partno)
		*partno = m;
	count(cxt);
	return q;
}

static int set_part(struct fdisk_context *cxt, size_t n, struct fdisk_partition *pa)
{
	struct sd_partition p = convert(pa);
	int r = gpt_set_partition(cxt, n, pa);
	int q = sd.set(ours(cxt), n, &p);

	if (r != 0 && q == 0)
		die("changes the partition");
	return q;
}

static int del_part(struct fdisk_context *cxt, size_t n)
{
	int r = gpt_delete_partition(cxt, n);
	int q = sd.del(ours(cxt), n);

	if (r != 0 && q == 0)
		die("deletes the partition");
	count(cxt);
	return q;
}

static int part_is_used(struct fdisk_context *cxt, size_t n)
{
	struct sd_partition p = { 0 };
	int r = sd.get(ours(cxt), n, &p);

	free(p.type);
	free(p.uuid);
	free(p.name);
	free(p.attrs);
	return r == 1;
}

static int write_table(struct fdisk_context *cxt)
{
	if (valid_pmbr(cxt) == GPT_MBR_HYBRID)
		fdisk_warnx(cxt, _("The device contains hybrid MBR -- writing GPT only."));
	return sd.write(ours(cxt));
}

static int reset_alignment(struct fdisk_context *cxt)
{
	int r = gpt_reset_alignment(cxt);
	struct sd_table t = { 0 };

	if (label(cxt)->ours)
		t = table(cxt);
	if (t.is_gpt) {
		cxt->first_lba = t.first_lba;
		cxt->last_lba = t.last_lba;
	}
	return r;
}

static int verify(struct fdisk_context *cxt __attribute__((__unused__)))
{
	die("cannot verify tables");
}

static int reorder(struct fdisk_context *cxt __attribute__((__unused__)))
{
	die("cannot sort partitions");
}

static int toggle_flag(struct fdisk_context *cxt __attribute__((__unused__)), size_t i __attribute__((__unused__)),
		       unsigned long flag __attribute__((__unused__)))
{
	die("cannot change single flags");
}

static const struct fdisk_label_operations operations = {
	.probe = probe,
	.write = write_table,
	.verify = verify,
	.create = create,
	/* Where to read what is on the disk then. */
	.locate = gpt_locate_disklabel,
	.get_item = get_item,
	.set_id = set_id,
	.get_part = get_part,
	.set_part = set_part,
	.add_part = add_part,
	.del_part = del_part,
	.reorder = reorder,
	.part_is_used = part_is_used,
	.part_toggle_flag = toggle_flag,
	.deinit = deinit,
	.reset_alignment = reset_alignment,
};

struct fdisk_label *fdisk_new_gpt_label(struct fdisk_context *cxt)
{
	struct fdisk_label *theirs = original_new_gpt_label(cxt);
	struct label *lb = theirs ? calloc(1, sizeof(*lb)) : NULL;

	if (lb) {
		memcpy(lb, theirs, sizeof(lb->theirs));
		lb->theirs.head.op = &operations;
	}
	free(theirs);
	return (struct fdisk_label *) lb;
}

int fdisk_gpt_is_hybrid(struct fdisk_context *cxt)
{
	return original_is_hybrid(cxt);
}

int fdisk_gpt_set_npartitions(struct fdisk_context *cxt, uint32_t nents)
{
	if (table(cxt).nents != nents)
		die("has no tables of another size");
	return 0;
}

int fdisk_gpt_get_partition_attrs(struct fdisk_context *cxt __attribute__((__unused__)), size_t partnum __attribute__((__unused__)),
				  uint64_t *attrs __attribute__((__unused__)))
{
	die("has no attributes as numbers");
}

int fdisk_gpt_set_partition_attrs(struct fdisk_context *cxt __attribute__((__unused__)), size_t partnum __attribute__((__unused__)),
				  uint64_t attrs __attribute__((__unused__)))
{
	die("has no attributes as numbers");
}

void fdisk_gpt_disable_relocation(struct fdisk_label *lb __attribute__((__unused__)), int disable)
{
	if (disable)
		die("always moves the backup to the end");
}

void fdisk_gpt_enable_minimize(struct fdisk_label *lb __attribute__((__unused__)), int enable)
{
	if (enable)
		die("always has the backup at the end");
}
