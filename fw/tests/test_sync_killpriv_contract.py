"""Execute the patched killpriv decision against observable kernel-call stubs.

The patch keeps the full function as context, so this test compiles the actual
guard rather than a second implementation. Negotiation and backing-write
behavior remain integration coverage.
"""

import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


PATCH = (Path(__file__).resolve().parents[1] / "patches" /
         "0060-fuse-sync-killpriv.patch")


def candidate_section(relative):
    text = PATCH.read_text()
    start = text.index(f"--- a/{relative}\n")
    end = text.find(f"\n--- a/", start + 1)
    section = text[start:end if end >= 0 else len(text)]
    in_hunk = False
    lines = []
    for line in section.splitlines():
        if line.startswith("@@"):
            in_hunk = True
        elif in_hunk and line.startswith((" ", "+")):
            lines.append(line[1:])
    return "\n".join(lines)


def function(source, signature):
    start = source.index(signature)
    opening = source.index("{", start)
    depth = 1
    for position in range(opening + 1, len(source)):
        if source[position] == "{":
            depth += 1
        elif source[position] == "}":
            depth -= 1
            if depth == 0:
                return source[start:position + 1]
    raise ValueError(f"Incomplete function context: {signature}")


class SyncKillprivContractTests(unittest.TestCase):
    def test_guard_skips_only_the_capability_query(self):
        compiler = shutil.which("cc")
        if compiler is None:
            self.skipTest("C compiler required for killpriv contract harness")
        source = candidate_section("fs/inode.c")
        actual = "\n".join([
            function(source, "static bool pvisor_sync_killpriv("),
            function(source, "int dentry_needs_remove_privs("),
        ])
        header = candidate_section("include/linux/fs.h")
        definitions = "\n".join(re.findall(
            r"^#define SB_I_PVISOR_SYNC_KILLPRIV\s+.*$", header, re.M
        ))
        harness = PRELUDE + "\n" + definitions + "\n" + actual + "\n" + CASES
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            source_file = directory / "killpriv-contract.c"
            executable = directory / "killpriv-contract"
            source_file.write_text(harness)
            subprocess.run([
                compiler, "-std=c11", "-Wall", "-Wextra", "-Werror",
                "-Wno-unused-parameter", str(source_file), "-o", str(executable),
            ], check=True)
            subprocess.run([str(executable)], check=True)


PRELUDE = r"""
#include <assert.h>
#include <errno.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>

#define ATTR_KILL_SUID 0x1
#define ATTR_KILL_SGID 0x2
#define ATTR_KILL_PRIV 0x4

struct mnt_idmap { int unused; };
struct super_block { unsigned long s_iflags; };
struct inode {
    struct super_block *i_sb;
    bool nonsec;
    unsigned int i_mode;
};
struct dentry { struct inode *inode; };

static int suid_mask;
static int need_ret;
static int need_calls;

static struct inode *d_inode(struct dentry *dentry)
{
    return dentry->inode;
}

static bool IS_NOSEC(struct inode *inode)
{
    return inode->nonsec;
}

static int setattr_should_drop_suidgid(struct mnt_idmap *idmap,
                                       struct inode *inode)
{
    return suid_mask;
}

static int security_inode_need_killpriv(struct dentry *dentry)
{
    need_calls++;
    return need_ret;
}
"""

CASES = r"""
int main(void)
{
    struct mnt_idmap idmap = {0};
    struct super_block sb = {0};
    struct inode inode = {&sb, false, 0};
    struct dentry dentry = {&inode};

    /* Exclusive server: no cap query, suid mask still computed. */
    sb.s_iflags = SB_I_PVISOR_SYNC_KILLPRIV;
    suid_mask = ATTR_KILL_SUID;
    need_ret = 1;
    need_calls = 0;
    assert(dentry_needs_remove_privs(&idmap, &dentry) == ATTR_KILL_SUID);
    assert(need_calls == 0);

    /* No suid and no cap query. */
    suid_mask = 0;
    assert(dentry_needs_remove_privs(&idmap, &dentry) == 0);
    assert(need_calls == 0);

    /* Ordinary filesystem: query capability and preserve its error. */
    sb.s_iflags = 0;
    need_ret = 1;
    need_calls = 0;
    assert(dentry_needs_remove_privs(&idmap, &dentry) == ATTR_KILL_PRIV);
    assert(need_calls == 1);
    need_ret = 0;
    assert(dentry_needs_remove_privs(&idmap, &dentry) == 0);
    assert(need_calls == 2);
    need_ret = -EPERM;
    assert(dentry_needs_remove_privs(&idmap, &dentry) == -EPERM);
    assert(need_calls == 3);

    /* S_NOSEC still short-circuits before the flag is inspected. */
    sb.s_iflags = SB_I_PVISOR_SYNC_KILLPRIV;
    inode.nonsec = true;
    need_calls = 0;
    assert(dentry_needs_remove_privs(&idmap, &dentry) == 0);
    assert(need_calls == 0);

    return 0;
}
"""


if __name__ == "__main__":
    unittest.main()
