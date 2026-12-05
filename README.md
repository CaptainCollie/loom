# loom

*Tool to create nested file and directory structures.*

## WORK IN PROGRESS

### Navigate directories

Run `loom --directory <path>` (or `loom -C <path>`) to browse a directory.
The positional argument keeps its original meaning as a structure pattern:
`loom -C <path> 'src/{main.rs,lib.rs}'` creates it inside that directory, and
`--dry-run` previews creation as before. Paths can contain spaces.

In the tree, `g` opens a directory-path prompt (relative to the current root or
absolute), `o` makes the selected directory the root, and `u` goes to the parent.
The previous root is selected after moving to its parent. Esc cancels the prompt
or directory check; an invalid/inaccessible path leaves the current root intact.

`h` toggles hidden entries (dot names, plus the hidden attribute on Windows);
`I` toggles Git-ignored entries. Both are shown by default for compatibility and
their states appear in the tree header. Filters are for the tree: project search
keeps its existing scope. Explicitly revealing a search result or the previous
root keeps that path and its ancestors visible as a `[revealed]` exception.
Changing a visibility toggle clears that exception. Themes and visibility choices survive root
changes; root-bound search, Git and size jobs are cancelled and rebuilt.

### Create a structure

Press `s`, enter a structure pattern, and expand the new directories.

<img src="assets/demo-create.gif" alt="Creating a directory structure in loom" width="900">

### Rename a file

Select a file and press `F2` to rename it.

<img src="assets/demo-rename.gif" alt="Renaming a file in loom" width="900">

### Copy, move, and select entries

In the tree, `Space` toggles a mark and `A` marks all visible existing entries
below the root. Marks survive collapsing directories and changing filters; the
header shows their total, including hidden marks. Changing the root clears marks.
If no marks exist, file operations use the focused entry. A marked directory
covers marked descendants once.

Press `y` to copy or `x` to cut, navigate to the destination, then `p` to paste.
A focused file uses its parent as the destination. The file clipboard survives
root changes, so `g` / `u` / `o` can take you to another tree before pasting.
`Esc` clears marks, then the clipboard; during an operation it requests cancellation.
`Backspace` deletes marked entries with a count/path confirmation; rename remains
an operation on the focused entry.

Existing destinations are never overwritten or merged. Copies are staged beside
the destination and published only after that entry is complete. Cancellation or
failure preserves completed entries and reports partial progress; it does not
roll back the entire batch. An interrupted process can leave `.loom-copy-*`
staging directories containing unfinished copies.

Copy supports regular files and directories, including hidden/ignored contents,
with basic permissions; links, reparse points, and special files are rejected.
Ownership, timestamps, ACLs, and extended attributes are not copied. Move uses a
safe rename and keeps filesystem metadata; moves across filesystems are refused
without deleting the source. These path-based operations require stable parent
directories; they do not isolate against concurrent external directory replacement.

### Find a file

Press `/` to filter the tree by path. Press Enter to reveal the selected file.

<img src="assets/demo-find-file.gif" alt="Finding a file inside collapsed directories" width="900">

### Search file contents

Press `Ctrl+F` to search across files, Enter to open a matching line, and Esc to return to the results.

<img src="assets/demo-find-text.gif" alt="Searching file contents and opening a matching line" width="900">

### Inspect Git changes

Open a changed file, press `n` to jump to a change, and `v` to inspect its diff.

<img src="assets/demo-git-diff.gif" alt="Inspecting Git changes and viewing a diff" width="900">

### Edit a file

Press `i` in the tree or file viewer to edit the working file. `Enter` still opens
the viewer. The built-in editor is the default; it loads text in the background
and has no fixed file-size limit, although text and undo history need RAM.

Editing uses the same syntax theme as the viewer, including installed themes and
the "No highlighting" choice. Highlighting follows the in-memory text before it
is saved, with a short delay while typing. Large lines or expensive parsing fall
back to plain text without blocking editing. Choose the syntax theme with `t` in
the viewer before entering the editor.

Changes are saved to the original file every second. `Ctrl+S` saves immediately;
`Esc` saves and returns, and `Ctrl+Q` saves and quits loom. These exit actions save
even when periodic autosave is disabled. A failed save keeps the buffer open and
offers retry, discard, or cancel.

A background recovery journal checkpoints unsaved changes about once a second.
It creates no copy when opening a file; after the first dirty checkpoint it records
only changed text, with periodic compaction. A crash can lose changes since the
last completed checkpoint. Normal saves and explicit discards remove the journal.

After an interrupted session loom offers recovery for files under the current
root; press `R` in the tree to reopen the list. Enter restores a draft only when
the original is unchanged, then normal autosave applies. If the original changed
or disappeared, `e` exports a new UTF-8 copy without overwriting existing files.
Delete discards a journal after confirmation. Journals used by another live loom
session are skipped; incomplete or corrupt trailing records are ignored.

Recovery uses the local application data directory (`loom/recovery`); set
`LOOM_RECOVERY_DIR` to choose another location. Journals contain file contents and
native paths. On Unix, newly created recovery directories/files use 0700/0600.
Keep this directory private. Recovery errors are displayed in the editor.

Use arrows, Home/End, PageUp/PageDown, and Ctrl+Home/End to navigate. Shift extends
the selection; Ctrl+A selects all. Ctrl+C/X/V use loom's internal clipboard
(Ctrl+C copies instead of quitting in the editor). Terminal paste is supported.
Ctrl+Z undoes, Ctrl+Y redoes, and Ctrl+R reloads with a discard confirmation.

The editor preserves UTF-8/UTF-16 BOMs, existing line endings, and UTF-8,
UTF-16 LE/BE, Windows-1251, KOI8-R, or CP866 encoding. Characters unavailable in
the original encoding prevent saving. Binary, ambiguously decoded, symbolic-link,
and hard-linked files are not edited internally. External changes block saving
until the file is reloaded; loom does not silently overwrite a detected conflict.
Saving replaces the file, so external filesystem watchers may observe a replacement.
On Unix, saving also requires preserving ownership and access controls. If custom
extended attributes or ACLs cannot be preserved safely, the save is refused and
the buffer remains available; use an external editor for such files.

#### Find and replace in the editor

`F3` / `Ctrl+F` opens find; `F4` / `Ctrl+H` opens find and replace.
`F7` toggles regular expressions and `F8` toggles case sensitivity (literal,
case-sensitive search is the default). Enter / Shift+Enter selects the next /
previous match, wrapping around the document. Tab switches between the fields.
`F5` replaces the selected match. `F6` prepares replacement of all matches;
review the count and press Enter to apply or Esc to cancel. Replace-all is one
undo operation. Esc closes the panel before leaving the editor.

Search includes unsaved text, long lines and multiline matches across rope
chunks. Regex syntax follows Rust regex: `(?m)` enables line anchors and `(?s)`
allows `.` to cross line breaks; use `\r?\n` to cover both LF and CRLF.
Regex replacements support `$0`, `$1`, `$name`, `${name}`, `$$`, `\n`, `\t`,
and `\\`; `\n` inserts the document's preferred line ending. Captured text is
preserved exactly. Unknown groups or unsupported escapes are errors; in literal
mode replacement text is inserted literally. Empty replacement deletes matches.
Work runs in the background; edits or changed queries invalidate old results.
Cancellation is checked between regex calls, so an in-flight call may finish
before the latest request starts. Visible-match caching is bounded; navigation
and replacement still consider all matches.

#### Editor settings

Create `loom/config.json` under your platform's configuration directory
(`%APPDATA%` on Windows, `$XDG_CONFIG_HOME` or `~/.config` on Linux/FreeBSD,
`~/Library/Application Support` on macOS). Settings are read when editing starts;
an absent file uses these defaults:

```json
{
  "editor": { "kind": "builtin" },
  "autosave": { "enabled": true, "interval_ms": 1000 }
}
```

`interval_ms` must be a positive integer. Autosave writes only modified buffers,
with at most one save in progress. For large files a save can take more than one
second; typing remains available and newer changes are saved in a subsequent pass.

To use Neovim instead:

```json
{
  "editor": {
    "kind": "external",
    "program": "nvim",
    "args": ["+{line}", "--", "{file}"],
    "mode": "terminal"
  }
}
```

For Zed:

```json
{
  "editor": {
    "kind": "external",
    "program": "zed",
    "args": ["{file}:{line}:{column}"],
    "mode": "gui"
  }
}
```

`program` is an executable name or path; `args` is an argument array, without shell
evaluation. `{file}` is the file path, `{line}` is the selected line, and `{column}`
is currently `1`. The working directory is the project root. `terminal` gives the
editor the terminal and waits for it to exit; `gui` launches it separately while
loom remains available. External editors manage their own saving and autosave.
