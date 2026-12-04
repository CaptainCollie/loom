# loom

*Tool to create nested file and directory structures.*

## WORK IN PROGRESS

### Create a structure

Press `s`, enter a structure pattern, and expand the new directories.

<img src="assets/demo-create.gif" alt="Creating a directory structure in loom" width="900">

### Rename a file

Select a file and press `F2` to rename it.

<img src="assets/demo-rename.gif" alt="Renaming a file in loom" width="900">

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
offers retry, discard, or cancel. There is no crash-recovery journal yet.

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
