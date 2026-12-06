//! The `setup` command: point the project's `.mcp.json` at a channel and
//! install the `agent-mailroom` skill where agents will find it. It writes
//! three things into the current directory: an `agent-mailroom` entry in
//! `.mcp.json`, the skill file `.agents/skills/agent-mailroom/SKILL.md`, and a
//! symlink to that directory at `.claude/skills/agent-mailroom`.
//! `.mcp.json` is left untouched when its entry is already correct, and
//! otherwise replaced through a temporary file and a rename, so an MCP client
//! never reads it half-written. The skill file is always replaced the same
//! way.
//!
//! `main` calls `run` with the parsed `SetupArgs`. `run_in` does the work in
//! any directory, which the tests and `run` both use. The skill text comes
//! from `skill_template.md`, built into the binary. The channel name is checked
//! with `names::is_valid_channel_name`, the same rule the HTTP router applies.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use serde_json::{Value, json};

use super::SetupArgs;
use crate::names::is_valid_channel_name;

/// The skill text, built into the binary, with `{{channel}}` and `{{port}}`
/// placeholders that `write_skill` fills in.
const SKILL_TEMPLATE: &str = include_str!("skill_template.md");
/// The directory holding the skill file, relative to the project root.
/// `.agents/skills` is where the skill itself lives; other tools find it
/// through links such as `SKILL_LINK`.
const SKILL_DIR: &str = ".agents/skills/agent-mailroom";
/// The symlink Claude Code reads the skill through, relative to the project
/// root.
const SKILL_LINK: &str = ".claude/skills/agent-mailroom";
/// What `SKILL_LINK` points to. It is relative to the directory holding the
/// link (`.claude/skills`), so the project can move without breaking it.
const SKILL_LINK_TARGET: &str = "../../.agents/skills/agent-mailroom";

/// Runs `setup` in the current directory. The channel is `--channel`, or the
/// directory's name when the flag is absent. On success it prints one line
/// naming what was written.
///
/// # Errors
///
/// Returns an error if the current directory cannot be read, no channel name
/// can be derived from it (for example at the filesystem root, or when its name
/// is not UTF-8), or `run_in` fails.
pub fn run(args: SetupArgs) -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::current_dir()?;
    let channel = match args.channel {
        Some(c) => c,
        None => dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .ok_or("cannot derive a channel name from the current directory; pass --channel")?,
    };
    match run_in(&dir, &channel, args.port)? {
        McpJson::Written => {
            println!("channel {channel}: wrote .mcp.json, {SKILL_DIR}/SKILL.md and {SKILL_LINK}");
        }
        McpJson::Unchanged => println!(
            "channel {channel}: .mcp.json already up to date; wrote {SKILL_DIR}/SKILL.md and {SKILL_LINK}"
        ),
    }
    Ok(())
}

/// What `setup` did with `.mcp.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpJson {
    /// The `agent-mailroom` entry was added or changed and the file replaced.
    Written,
    /// The entry already held the URL `setup` would write, so the file was
    /// not touched.
    Unchanged,
}

/// Writes the `.mcp.json` entry, the skill file and the skill symlink into
/// `dir`, in that order, and says whether `.mcp.json` changed. The channel
/// name is checked first, so a bad name leaves the directory untouched.
/// Running it again is safe: a correct `.mcp.json` entry and a correct
/// symlink are left alone, a changed entry replaces the file, and the skill
/// file is rewritten.
///
/// # Errors
///
/// Returns `InvalidInput` for a channel name outside `^[A-Za-z0-9._-]+$`. Also
/// returns the error from any of the three steps: an unreadable or malformed
/// `.mcp.json`, a failed write, or a skill link path that holds a real file or
/// directory.
pub fn run_in(dir: &Path, channel: &str, port: u16) -> std::io::Result<McpJson> {
    validate_channel(channel)?;
    let mcp_json = write_mcp_json(dir, channel, port)?;
    write_skill(dir, channel, port)?;
    link_skill(dir)?;
    Ok(mcp_json)
}

/// Checks `channel` before anything is written. The channel name becomes a URL
/// path segment and a CLI argument, so only letters, digits, `.`, `_` and `-`
/// are allowed. The error message ends with `pass --channel` because the name
/// usually comes from the directory name, which the user can override.
fn validate_channel(channel: &str) -> std::io::Result<()> {
    if is_valid_channel_name(channel) {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "channel name {channel:?} must be non-empty and use only letters, digits, '.', '_' and '-'; pass --channel"
            ),
        ))
    }
}

/// Sets `mcpServers["agent-mailroom"]` in `dir/.mcp.json` to the HTTP URL of
/// `channel` on `port`, creating the file if it is missing. Every other key and
/// server entry stays as it was, in its original order (the `preserve_order`
/// feature of `serde_json`). A file that is not valid JSON, or whose top level
/// or `mcpServers` is not an object, is an error and is left unchanged, since
/// overwriting it would discard the user's other servers.
///
/// The entry is compared as parsed JSON, so an entry that already matches is
/// left alone and the file keeps its formatting. A changed file is written
/// with `replace_file`, so a client reading `.mcp.json` at the same moment
/// sees the old file or the new one, never part of one.
fn write_mcp_json(dir: &Path, channel: &str, port: u16) -> std::io::Result<McpJson> {
    let path = dir.join(".mcp.json");
    let mut root: Value = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| std::io::Error::other(format!(".mcp.json is not valid JSON: {e}")))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e),
    };
    let Some(root_map) = root.as_object_mut() else {
        return Err(std::io::Error::other(".mcp.json must hold a JSON object"));
    };
    let servers = root_map.entry("mcpServers").or_insert_with(|| json!({}));
    if !servers.is_object() {
        return Err(std::io::Error::other(
            ".mcp.json mcpServers must be an object",
        ));
    }
    let entry = json!({
        "type": "http",
        "url": format!("http://127.0.0.1:{port}/channels/{channel}/mcp"),
    });
    if servers.get("agent-mailroom") == Some(&entry) {
        return Ok(McpJson::Unchanged);
    }
    servers["agent-mailroom"] = entry;
    let text = serde_json::to_string_pretty(&root).map_err(std::io::Error::other)?;
    replace_file(&path, (text + "\n").as_bytes())?;
    Ok(McpJson::Written)
}

/// Replaces the file at `path` with `contents` atomically: writes a temporary
/// file from `create_temp` in the same directory, flushes it to disk and
/// renames it over the original. A rename within one directory is atomic, so
/// the file is never seen half-written, and a failed write leaves the
/// original as it was (the temporary file is removed).
///
/// A symlink at `path` is followed and its target replaced, so the link
/// stays a link. A dangling symlink has no target to follow, so it is
/// replaced by a regular file. The new file ends with the original's
/// permissions; a new file gets the default ones.
fn replace_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let target = match std::fs::canonicalize(path) {
        Ok(target) => target,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(e),
    };
    let (temp, mut file) = create_temp(&target)?;
    let written = (|| {
        file.write_all(contents)?;
        // The umask may have narrowed the mode `create_temp` asked for; set
        // the original's bits exactly, which are never wider than intended.
        match std::fs::metadata(&target) {
            Ok(meta) => file.set_permissions(meta.permissions())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        file.sync_all()?;
        std::fs::rename(&temp, &target)
    })();
    if written.is_err() {
        // The original is untouched; only the partial temporary file goes.
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// Creates the temporary file `<name>.<pid>.tmp` next to `target` and returns
/// its path and the open file. It is created with `target`'s permission bits
/// (0666 before the umask when `target` does not exist), so it is never
/// readable by more users than the original, not even before the first
/// byte is written.
///
/// # Errors
///
/// Returns an error when `target` has no parent directory, its metadata
/// cannot be read, a leftover temporary file cannot be removed, or the file
/// cannot be created.
fn create_temp(target: &Path) -> std::io::Result<(std::path::PathBuf, std::fs::File)> {
    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
        return Err(std::io::Error::other(format!(
            "cannot write {}: it has no parent directory",
            target.display()
        )));
    };
    let mut temp_name = name.to_owned();
    temp_name.push(format!(".{}.tmp", std::process::id()));
    let temp = parent.join(temp_name);
    let mode = match std::fs::metadata(target) {
        Ok(meta) => meta.permissions().mode() & 0o7777,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0o666,
        Err(e) => return Err(e),
    };
    // `mode` applies only when the file is created, so a temporary file left
    // by an earlier run would keep its own permissions; remove it first.
    match std::fs::remove_file(&temp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temp)?;
    Ok((temp, file))
}

/// Renders the skill template for `channel` and `port` and writes it to
/// `SKILL_DIR/SKILL.md`, replacing any existing file. The file is
/// generated, so re-running `setup` after upgrading the binary installs the
/// current template, and edits to the old file are lost. It goes through
/// `replace_file`, like `.mcp.json`, so an agent reading the skill never
/// sees half of it and a symlinked skill file stays a link.
fn write_skill(dir: &Path, channel: &str, port: u16) -> std::io::Result<()> {
    let skill_dir = dir.join(SKILL_DIR);
    std::fs::create_dir_all(&skill_dir)?;
    let rendered = SKILL_TEMPLATE
        .replace("{{channel}}", channel)
        .replace("{{port}}", &port.to_string());
    replace_file(&skill_dir.join("SKILL.md"), rendered.as_bytes())
}

/// Makes `SKILL_LINK` a symlink to `SKILL_LINK_TARGET`. A link that already points
/// there is left alone, and a link that points elsewhere (including a dangling
/// one) is replaced. A real file or directory at that path is an error, because
/// it may hold the user's own work and `setup` should not delete it. The
/// symlink is Unix-only.
fn link_skill(dir: &Path) -> std::io::Result<()> {
    let link = dir.join(SKILL_LINK);
    if let Some(parent) = link.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::symlink_metadata(&link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if std::fs::read_link(&link)? == Path::new(SKILL_LINK_TARGET) {
                return Ok(());
            }
            std::fs::remove_file(&link)?;
        }
        Ok(_) => {
            return Err(std::io::Error::other(format!(
                "{SKILL_LINK} exists and is not a symlink; remove it and rerun"
            )));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::os::unix::fs::symlink(SKILL_LINK_TARGET, &link)
}

/// Tests for `run_in`. Each one works in a fresh temporary directory.
#[cfg(test)]
mod tests {
    use super::run_in;

    /// Case: a first run merges into an existing `.mcp.json` and writes the
    /// skill and link, and a second run with another port rewrites the skill
    /// and keeps the link. Fixture: a `.mcp.json` holding an `other` stdio
    /// server, channel `repo`, ports 7777 then 8000.
    #[test]
    fn writes_mcp_json_skill_and_symlink_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".mcp.json"),
            r#"{"mcpServers":{"other":{"type":"stdio","command":"x"}}}"#,
        )
        .unwrap();

        run_in(dir.path(), "repo", 7777).unwrap();

        let mcp: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(".mcp.json")).unwrap())
                .unwrap();
        assert_eq!(mcp["mcpServers"]["other"]["command"], "x");
        assert_eq!(mcp["mcpServers"]["agent-mailroom"]["type"], "http");
        assert_eq!(
            mcp["mcpServers"]["agent-mailroom"]["url"],
            "http://127.0.0.1:7777/channels/repo/mcp"
        );

        // The user's own server keeps its place ahead of the one setup adds.
        let text = std::fs::read_to_string(dir.path().join(".mcp.json")).unwrap();
        assert!(
            text.find("\"other\"").unwrap() < text.find("\"agent-mailroom\"").unwrap(),
            "{text}"
        );

        let skill_path = dir.path().join(".agents/skills/agent-mailroom/SKILL.md");
        let skill = std::fs::read_to_string(&skill_path).unwrap();
        assert!(skill.starts_with("---\nname: agent-mailroom\n"), "{skill}");
        assert!(skill.contains("agent-mailroom watch --channel repo --port 7777 --agent"));
        assert!(skill.contains("--exit-after 29m"));
        assert!(skill.contains("{\"restart\":"));
        assert!(skill.contains("Keep the watch running for the rest of the session"));
        assert!(skill.contains("`timeout_ms` set to 1800000"));
        assert!(skill.contains("select:mcp__agent-mailroom__register"));
        assert!(skill.contains("## 6. If the watch prints an error"));
        assert!(skill.contains("## 8. If the mailroom is unavailable"));
        assert!(skill.contains("agent-mailroom serve --port 7777"));
        assert!(!skill.contains("{{"));

        let link = dir.path().join(".claude/skills/agent-mailroom");
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            std::path::Path::new("../../.agents/skills/agent-mailroom")
        );
        assert!(link.join("SKILL.md").exists());

        // Second run with a new port overwrites the skill and keeps the symlink.
        run_in(dir.path(), "repo", 8000).unwrap();
        let skill = std::fs::read_to_string(&skill_path).unwrap();
        assert!(skill.contains("--port 8000"));
        assert!(!skill.contains("--port 7777"));
        assert!(link.join("SKILL.md").exists());
    }

    /// Case: `.mcp.json` is created when absent. Fixture: an empty directory
    /// and channel `my-repo`.
    #[test]
    fn creates_mcp_json_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        run_in(dir.path(), "my-repo", 7777).unwrap();
        let mcp: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(".mcp.json")).unwrap())
                .unwrap();
        assert_eq!(
            mcp["mcpServers"]["agent-mailroom"]["url"],
            "http://127.0.0.1:7777/channels/my-repo/mcp"
        );
    }

    /// Case: a channel name containing `.` is valid and appears in the URL.
    /// Fixture: an empty directory and channel `my.repo`.
    #[test]
    fn accepts_a_dotted_channel_name() {
        let dir = tempfile::tempdir().unwrap();
        run_in(dir.path(), "my.repo", 7777).unwrap();
        let mcp: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(".mcp.json")).unwrap())
                .unwrap();
        assert_eq!(
            mcp["mcpServers"]["agent-mailroom"]["url"],
            "http://127.0.0.1:7777/channels/my.repo/mcp"
        );
    }

    /// Case: a real directory at the link path is an error naming the path, not
    /// replaced. Fixture: a directory at `.claude/skills/agent-mailroom`.
    #[test]
    fn errors_when_the_skill_link_path_is_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".claude/skills/agent-mailroom")).unwrap();
        let err = run_in(dir.path(), "repo", 7777).unwrap_err();
        assert!(
            err.to_string().contains(".claude/skills/agent-mailroom"),
            "{err}"
        );
        assert!(err.to_string().contains("remove it and rerun"), "{err}");
    }

    /// Case: a symlink to another target is replaced with the correct one.
    /// Fixture: `.claude/skills/agent-mailroom` as a dangling symlink to
    /// `somewhere-else`.
    #[test]
    fn replaces_a_skill_link_that_points_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join(".claude/skills/agent-mailroom");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("somewhere-else", &link).unwrap();
        run_in(dir.path(), "repo", 7777).unwrap();
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            std::path::Path::new("../../.agents/skills/agent-mailroom")
        );
        assert!(link.join("SKILL.md").exists());
    }

    /// Case: names with a space, a slash or no characters are rejected with a
    /// message naming `--channel`, and nothing is written. Fixture: an empty
    /// directory and the names `my repo`, `a/b` and the empty string.
    #[test]
    fn rejects_channel_names_that_are_not_url_safe() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["my repo", "a/b", ""] {
            let err = run_in(dir.path(), bad, 7777).unwrap_err();
            assert!(err.to_string().contains("--channel"), "{bad:?}: {err}");
        }
        assert!(!dir.path().join(".mcp.json").exists());
    }

    /// The `.mcp.json` URL `setup` writes for channel `repo` on port 7777.
    const REPO_URL: &str = "http://127.0.0.1:7777/channels/repo/mcp";

    /// Case: a `.mcp.json` whose entry is already correct is left byte for
    /// byte as it was, so the user's formatting survives a rerun. Fixture: a
    /// compact one-line `.mcp.json` holding the exact entry for `repo` on
    /// 7777, which a rewrite would pretty-print.
    #[test]
    fn leaves_a_correct_mcp_json_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        let compact = format!(
            r#"{{"mcpServers":{{"agent-mailroom":{{"type":"http","url":"{REPO_URL}"}}}}}}"#
        );
        std::fs::write(&path, &compact).unwrap();

        run_in(dir.path(), "repo", 7777).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), compact);
    }

    /// Case: a changed `.mcp.json` is replaced by renaming a new file over
    /// it, not rewritten in place, so a reader never sees half a file; the
    /// temporary file is gone afterwards. Fixture: a `.mcp.json` holding only
    /// another server; the file's inode is compared before and after, and
    /// the directory is listed for leftovers.
    #[test]
    fn replaces_mcp_json_by_renaming_a_new_file_over_it() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        std::fs::write(&path, r#"{"mcpServers":{"other":{"command":"x"}}}"#).unwrap();
        let before = std::fs::metadata(&path).unwrap().ino();

        run_in(dir.path(), "repo", 7777).unwrap();

        assert_ne!(std::fs::metadata(&path).unwrap().ino(), before);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(".mcp.json."))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// Case: the replacement keeps the original file's permissions. Fixture:
    /// a `.mcp.json` with mode 0600 and no `agent-mailroom` entry.
    #[test]
    fn keeps_the_mode_of_mcp_json() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        run_in(dir.path(), "repo", 7777).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    /// Case: the temporary file is created with the original's mode, so it
    /// is never readable by more users than the original. Fixture: a
    /// `.mcp.json` with mode 0600; the temporary file is checked right after
    /// creation, before anything is written to it.
    #[test]
    fn create_temp_should_use_the_original_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let (temp, _file) = super::create_temp(&path).unwrap();

        let mode = std::fs::metadata(&temp).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & !0o600, 0, "temporary file mode {mode:o}");
    }

    /// Case: a temporary file left by an earlier run does not keep its wider
    /// mode. Fixture: a 0600 `.mcp.json` and a 0644 file already at the
    /// temporary path.
    #[test]
    fn create_temp_should_not_reuse_a_leftover_temporary_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let leftover = dir
            .path()
            .join(format!(".mcp.json.{}.tmp", std::process::id()));
        std::fs::write(&leftover, "old").unwrap();
        std::fs::set_permissions(&leftover, std::fs::Permissions::from_mode(0o644)).unwrap();

        let (temp, _file) = super::create_temp(&path).unwrap();

        assert_eq!(temp, leftover);
        let mode = std::fs::metadata(&temp).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & !0o600, 0, "temporary file mode {mode:o}");
    }

    /// Case: rewriting the skill file renames a new file over it rather than
    /// writing into the old one, so a reader never sees half a skill, and a
    /// symlinked skill file stays a link with its target rewritten. Fixture:
    /// a first `setup` run, the skill file's inode, then a second run; and a
    /// project whose `SKILL.md` links to `shared/SKILL.md`.
    #[test]
    fn replaces_the_skill_file_by_renaming_a_new_file_over_it() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        run_in(dir.path(), "repo", 7777).unwrap();
        let skill = dir.path().join(super::SKILL_DIR).join("SKILL.md");
        let before = std::fs::metadata(&skill).unwrap().ino();

        run_in(dir.path(), "repo", 7777).unwrap();

        assert_ne!(std::fs::metadata(&skill).unwrap().ino(), before);

        let linked = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(linked.path().join(super::SKILL_DIR)).unwrap();
        std::fs::create_dir(linked.path().join("shared")).unwrap();
        let target = linked.path().join("shared/SKILL.md");
        std::fs::write(&target, "old").unwrap();
        let link = linked.path().join(super::SKILL_DIR).join("SKILL.md");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let target_before = std::fs::metadata(&target).unwrap().ino();

        run_in(linked.path(), "repo", 7777).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("name: agent-mailroom")
        );
        assert_ne!(std::fs::metadata(&target).unwrap().ino(), target_before);
    }

    /// Case: a `.mcp.json` that is a symlink stays a symlink and its target
    /// gets the entry. Fixture: `.mcp.json` linking to `shared/mcp.json`,
    /// which holds `{}`.
    #[test]
    fn writes_through_a_symlinked_mcp_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("shared")).unwrap();
        let target = dir.path().join("shared/mcp.json");
        std::fs::write(&target, "{}").unwrap();
        let link = dir.path().join(".mcp.json");
        std::os::unix::fs::symlink("shared/mcp.json", &link).unwrap();

        run_in(dir.path(), "repo", 7777).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let mcp: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(mcp["mcpServers"]["agent-mailroom"]["url"], REPO_URL);
    }
}
