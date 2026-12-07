use anyhow::{Result, anyhow, bail};
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;
use tracing::{debug, warn};

/// Represents a pattern that matches one or more repositories. It has the
/// format: [provider]/<path>.
#[derive(Debug, Eq, PartialEq)]
pub struct RepoPattern {
    /// The provider (e.g., "github.com", "gitlab.com")
    pub provider: Option<String>,

    /// The repo path
    pub path: String,
}

/// Rewrite the clone URL a forge hands out into the `[provider]/<path>` form a
/// pattern is written in.
///
/// Every forge's "clone" button offers a URL, so a URL is what gets pasted onto
/// the command line, and the pattern it means is spelled out inside it. Taking
/// it literally instead left `workset clone https://github.com/jqlang/jq`
/// failing with "No provider specified" while the provider sat in plain sight,
/// and turned the SSH form into the clone URL
/// `https://git@github.com:jqlang/jq.git`, which git then rejected for having an
/// invalid port number.
///
/// The transport (scheme, credentials, and the `:` the SSH form puts between
/// host and path) says nothing a pattern records, so it is dropped here rather
/// than becoming part of a repo's name in the workspace. An HTTP(S) port is not
/// transport: it belongs to the provider, and the clone URL needs it back. The
/// port of any other scheme is that transport's — the SSH daemon's `2222`, the
/// git daemon's `9418` — and the clone, which always goes over HTTPS, can't
/// reach the forge there. Kept, it sent `workset clone
/// ssh://git@host:2222/owner/repo` to `https://host:2222/...`, where nothing
/// answers HTTPS, and filed the repo under `host:2222/` besides.
///
/// Also returns whether the input named its host explicitly — through a
/// scheme, a `user@` in front of it, or a port after it — rather than leaving
/// [`RepoPattern::from_str`] to guess whether the first component is one.
fn strip_url_syntax(pattern: &str) -> (String, bool) {
    let pattern = pattern.trim();
    // https://, ssh://, git://, git+ssh://
    let (scheme, pattern) = pattern
        .split_once("://")
        .map_or((None, pattern), |(scheme, rest)| (Some(scheme), rest));
    let keeps_port = scheme.is_none_or(|scheme| {
        scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
    });

    // The host is everything up to the first '/' — or, in the SSH form
    // `git@host:owner/repo`, up to the ':' inside that first component
    let (host, path) = pattern.split_once('/').unwrap_or((pattern, ""));
    let (user, host) = host
        .rsplit_once('@')
        .map_or((None, host), |(user, host)| (Some(user), host));
    let has_port = host
        .split_once(':')
        .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    let names_host = scheme.is_some() || user.is_some() || has_port;
    let host = match host.split_once(':') {
        // `host:1234` is a port and stays with the host; `host:owner` is the
        // SSH form's separator and becomes the '/' a pattern uses
        Some((host, rest)) if !rest.is_empty() && !rest.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{}/{}", host, rest)
        }
        Some((host, _)) if !keeps_port => host.to_string(),
        _ => host.to_string(),
    };

    let joined = if path.is_empty() {
        host
    } else {
        format!("{}/{}", host, path)
    };
    (joined.trim_end_matches('/').to_string(), names_host)
}

impl FromStr for RepoPattern {
    type Err = std::convert::Infallible;

    fn from_str(pattern: &str) -> std::result::Result<Self, Self::Err> {
        let (pattern, names_host) = strip_url_syntax(pattern);

        // A URL that spells out its host names the provider outright. A bare
        // pattern doesn't say, so its first component is a provider only if it
        // looks like a domain (contains '.'): `user/repo` stays a local path.
        // Applying that guess to URLs as well turned away the clone URL of
        // every forge on a dotless host — `https://localhost/...`,
        // `git@gitea:owner/repo` from an intranet — with "No provider
        // specified", while the provider sat in plain sight.
        let is_provider = |first: &str| (names_host && !first.is_empty()) || first.contains('.');
        Ok(match pattern.split_once('/') {
            Some((first, rest)) if is_provider(first) => Self {
                provider: Some(first.to_string()),
                // A clone URL's ".git" suffix names the repository on the
                // remote, not the directory it is checked out into. Left on, it
                // put `jq.git` in the workspace beside the `jq` the same repo
                // gets without the suffix, so the two spellings of one URL
                // cloned, dropped and restored as two unrelated repos. Only a
                // pattern that names a provider is URL-shaped; a bare local one
                // keeps whatever name it was given, so `drop` can still name a
                // directory that really does end in ".git".
                path: rest
                    .strip_suffix(".git")
                    .filter(|path| !path.is_empty())
                    .unwrap_or(rest)
                    .to_string(),
            },
            _ => Self {
                provider: None,
                path: pattern,
            },
        })
    }
}

impl RepoPattern {
    /// A pattern that names a path verbatim, for callers that already hold a
    /// workspace-relative path rather than something the user typed.
    ///
    /// Parsing is the wrong way to build one of those. [`FromStr`] reads its
    /// input as a clone URL — it strips a `.git` suffix, drops everything
    /// before `://`, drops the userinfo before an `@`, and turns the `:` of
    /// `host:owner` into a `/` — so a directory whose *name* happens to be
    /// URL-shaped comes back out as a different path. `github.com/user/repo.git`
    /// becomes `github.com/user/repo`, `evil@github.com/thing` becomes
    /// `github.com/thing`, and `host:owner` becomes `host/owner`. Those are all
    /// legal directory names, and a `drop` that rewrites one moves (or, with
    /// `--delete`, removes) a repo the user never named.
    ///
    /// The path still goes through [`Workspace::repo_path`] before anything is
    /// touched, so a verbatim pattern is no more able to escape the workspace
    /// than a parsed one.
    pub fn from_relative_path(path: &str) -> Self {
        Self {
            provider: None,
            path: path.to_string(),
        }
    }

    /// Get the full path including provider if it exists
    pub fn full_path(&self) -> String {
        match &self.provider {
            Some(provider) => format!("{}/{}", provider, self.path),
            None => self.path.clone(),
        }
    }
}

/// Whether this path holds a character that changes the text around it
/// instead of occupying a column of its own: the C0/C1 controls, plus the
/// bidi embeddings, overrides and isolates.
///
/// These are the characters [`quote_path`] quotes a path for, and a path
/// without any of them is one that can be written into line-oriented output
/// verbatim. A caller that can quote should; this is for the ones that can't,
/// and have to leave the path out instead.
pub fn path_rewrites_output(path: &str) -> bool {
    path.contains(must_escape)
}

/// The C0/C1 control characters, plus the bidi embeddings, overrides and
/// isolates: what they all have in common is that they change the text
/// around them instead of occupying a column of their own.
fn must_escape(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Printable form of a path, C-style quoted when it holds characters that
/// would rewrite the output around it rather than just adding to it. A path
/// that needs no quoting is returned untouched.
///
/// A repo's directory name is not workset's to choose. On Unix it may hold
/// any byte but `/` and NUL, and a repo can arrive as *files* — a tarball, a
/// shared directory, a copy someone handed over — so whoever assembled it
/// decides what its name says. workset reports repos one per line, and that
/// line is what the user reads before deciding what to drop, so a name
/// holding a newline doesn't just look odd, it forges rows:
///
/// ```text
///   github.com/acme/tool - ⚠ modified
///   github.com/acme/other - ✓ clean
/// ```
///
/// is what `workset list` printed for a *single* clean repo whose directory
/// was named `github.com/acme/tool - ⚠ modified\n  github.com/acme/other - ✓
/// clean`. A carriage return or an ESC sequence does the same job by erasing
/// what was already written on the line (`...\r  safe-repo - ✓ clean`), and
/// the bidi formatting characters by reordering it.
///
/// git has the same problem with pathnames in its own output and answers it
/// the same way, with the C-style quoting of `core.quotePath`; the quotes are
/// part of the answer, because they are what tells the user that what they
/// are looking at is not literally the name.
///
/// [`path_rewrites_output`] is the same test without the quoting, for the
/// callers that can't quote.
pub fn quote_path(path: &str) -> std::borrow::Cow<'_, str> {
    if !path_rewrites_output(path) {
        return std::borrow::Cow::Borrowed(path);
    }

    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('"');
    for c in path.chars() {
        match c {
            // Escaped only inside a quoted name, so that the quoting stays
            // unambiguous; on their own neither character is worth quoting a
            // name for
            '"' | '\\' => {
                quoted.push('\\');
                quoted.push(c);
            }
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            c if must_escape(c) => quoted.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    std::borrow::Cow::Owned(quoted)
}

/// What shape of repository a directory is.
///
/// Both shapes end the walk below down that branch — what sits inside a
/// repository is that repository's content, not more repos — but each caller
/// wants only one of them: the working set is made of worktrees, and the
/// library of the bare git directories a drop moves into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepoKind {
    /// A directory holding a `.git`, which is what a repo in the workspace is
    Worktree,
    /// A git directory itself rather than a worktree with one in it: a bare
    /// repository, or the `.git` directory of a non-bare one
    Bare,
}

/// Which shape of repository `path` is, or None when it is neither.
///
/// `.git` decides first, because a directory holding one is a worktree
/// however the git directory inside it is configured. The bare test is the
/// cheap one git itself uses — a `HEAD`, an `objects` directory and a `refs`
/// directory — and `HEAD` is stat'd first, because almost nothing else has
/// one and the other two cost nothing once it's missing.
fn repo_kind(path: &Path) -> Option<RepoKind> {
    if path.join(".git").exists() {
        Some(RepoKind::Worktree)
    } else if path.join("HEAD").is_file()
        && path.join("objects").is_dir()
        && path.join("refs").is_dir()
    {
        Some(RepoKind::Bare)
    } else {
        None
    }
}

/// Every repository at or under `path`, with the shape each one is, in path
/// order.
///
/// The walk stops at the first repository on each branch. Walking through one
/// instead is what made every command pay for the library: `drop` stores each
/// repo as a bare git directory under `.workset/`, and `.workset/` lives in
/// the workspace, so the walk that enumerates the working set descended
/// through every library entry's whole object store — a 256-way fanout per
/// repo, thousands of directories that cannot hold a workspace repo — to find
/// nothing in any of them. The cost grew with the library, which is the part
/// of a workspace this tool exists to let you grow.
///
/// A directory that can't be read is skipped rather than reported, so the
/// walk always yields whatever it could reach.
fn find_repos(path: &Path) -> Vec<(PathBuf, RepoKind)> {
    match repo_kind(path) {
        Some(kind) => vec![(path.to_path_buf(), kind)],
        None => find_repos_below(path),
    }
}

/// The repositories under `path`, without `path` itself ever being one of
/// them.
///
/// Same walk as [`find_repos`], minus the test that stops it on the spot when
/// the starting directory is a repo. Only a root is searched this way: see
/// [`Workspace::repos_under`].
fn find_repos_below(path: &Path) -> Vec<(PathBuf, RepoKind)> {
    // `read_dir` hands entries back in whatever order the filesystem keeps
    // them, which is neither alphabetical nor the same on two machines
    // holding the same repos. Every caller shows this list to someone —
    // `workset list`, the drop report, the completion candidates, the library
    // listing — so walking in name order is what makes their output the same
    // everywhere, and a depth-first walk of sorted entries comes out sorted
    // by path.
    let Ok(entries) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|entry| entry.file_name());

    let mut found: Vec<(PathBuf, RepoKind)> = Vec::new();
    for entry in entries {
        // Only traverse real directories. `file_type` doesn't follow
        // symlinks, so a symlinked directory is skipped: whatever it points
        // at lives somewhere else, and a repo found through one would be
        // reported under a root-relative path that doesn't name where it
        // actually is. Acting on that path — dropping it into the library,
        // restoring it back out, deleting it — reaches back out through the
        // link and touches a repo the root never contained. A link that
        // points at one of its own ancestors has no bottom to reach either,
        // so descending through one is a walk that never ends.
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }

        found.extend(find_repos(&entry.path()));
    }

    found
}

/// Just the paths of the repositories that have a worktree, dropping the bare
/// ones the walk stopped at along the way.
///
/// A bare repository is a repository too, so the walk stops at one as well —
/// it just isn't reported, because every caller of this wants the working
/// set: repos with a worktree to show a status for, to drop, to open a shell
/// in.
fn worktrees(repos: Vec<(PathBuf, RepoKind)>) -> Vec<PathBuf> {
    repos
        .into_iter()
        .filter(|(_, kind)| *kind == RepoKind::Worktree)
        .map(|(repo, _)| repo)
        .collect()
}

/// Return the config text with every `worktree` entry removed from its
/// `[core]` sections, and `core.bare` set to `bare` when one is given.
///
/// `core.worktree` names the directory a git directory keeps its worktree in,
/// and git honours it over the directory the `.git` is sitting in. workset's
/// model leaves no room for that: a repo in the workspace *is* the directory
/// holding its `.git`, which is the path a drop moves into the library and a
/// restore checks back out. A library entry that carried the key aimed the
/// restore's checkout wherever the key pointed — the repo's tracked files were
/// written to an absolute path outside the workspace, and the directory the
/// restore had just made in the workspace was left empty — and `.git` is part
/// of whatever a repo was when it arrived, so the key need not be one the user
/// ever set.
///
/// Removing it costs the repo nothing a drop hadn't already taken: a relative
/// path no longer resolves once the git directory lives in the library, and an
/// absolute one names the worktree the drop just deleted.
///
/// The edit goes through the same parser gix reads a repository's config with,
/// rather than over the lines of the file, because the shape of a line is not
/// what decides whether git reads a key. A variable may sit on the section
/// header's own line (`[core] worktree = /outside`), a header may be followed
/// by a comment (`[core] ; mine`) that leaves the keys under it in `core` all
/// the same, and a value may be quoted or continued across lines. Matching
/// `[core]` as a whole line missed the first two spellings, so the entry this
/// exists to remove went into the library with the repo and came back out
/// with it — and splicing `bare` in after the literal text `[core]` appended
/// it to whatever variable shared that line, which left the library holding a
/// config git refuses to read at all.
fn edited_config(config: &gix::bstr::BStr, bare: Option<bool>) -> Result<gix::bstr::BString> {
    let mut file = gix::config::File::try_from(config)?;

    // Every `[core]` section, because git reads the key from any of them —
    // not just from the last, which is only where its *value* comes from.
    // `[core "sub"]` is a section of its own and so is `[submodule]`: a
    // `worktree` in either is that section's business and stays.
    let core_sections: Vec<_> = file
        .sections_and_ids_by_name("core")
        .into_iter()
        .flatten()
        .filter(|(section, _)| section.header().subsection_name().is_none())
        .map(|(_, id)| id)
        .collect();
    for id in core_sections {
        if let Some(mut section) = file.section_mut_by_id(id) {
            // One entry at a time, so a section naming the key more than once
            // loses every one of them
            while section.remove("worktree").is_some() {}
        }
    }

    if let Some(bare) = bare {
        // Into the last `[core]` section, which is the one git takes the
        // value from, or a new one when the config has none
        file.section_mut_or_create_new("core", None)?
            .set("bare", if bare { "true" } else { "false" })?;
    }

    Ok(file.to_bstring())
}

/// Clone a repository (from a remote URL or a local path) into the given
/// destination directory, creating parent directories as needed
///
/// The clone reads the user's git configuration and environment the way
/// `git clone` does. Isolating it, as the library's own repo opens are, left
/// out everything a user sets up so that clones of their repos work at all:
/// a global `url.<base>.insteadOf` (the usual way of sending `https://` URLs
/// over SSH), credential helpers, proxies, and `GIT_TERMINAL_PROMPT=0`, which
/// a script sets so that a repo it can't reach fails instead of waiting on a
/// prompt. The repo being created has no configuration of its own yet, so
/// nothing in it can be untrusted.
///
/// Raising `should_interrupt` asks the clone to stop at the next object it
/// receives or file it writes. That is a request and not a result: the fetch
/// answers it with an error, but a checkout that was cut short still returns
/// the repository, so a caller that raises the flag has to read it back to
/// know whether what it was handed is whole.
pub fn gix_clone(url: &str, dest: &Path, should_interrupt: &AtomicBool) -> Result<gix::Repository> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut prepare_fetch = gix::clone::PrepareFetch::new(
        url,
        dest,
        gix::create::Kind::WithWorktree,
        gix::create::Options::default(),
        gix::open::Options::default(),
    )?;
    let (mut prepare_checkout, _) =
        prepare_fetch.fetch_then_checkout(gix::progress::Discard, should_interrupt)?;
    let (repo, _) = prepare_checkout.main_worktree(gix::progress::Discard, should_interrupt)?;

    Ok(repo)
}

/// How often a clone in flight is checked for having been interrupted
const INTERRUPT_POLL: Duration = Duration::from_millis(25);

/// How long an interrupted clone is given to stop by itself before what it
/// made is taken from under it. One that is receiving objects or writing
/// files notices within a few of them; one that is waiting — on a server
/// that has gone quiet, or on the user at a credential prompt — never does.
const INTERRUPT_GRACE: Duration = Duration::from_millis(250);

/// Rewrite `core.bare` in the given git directory's own config file, dropping
/// any `core.worktree` along with it. The library keeps its copies bare and a
/// workspace checkout is not, so a repo is flipped on its way in and back on
/// its way out; see [`strip_core_worktree`] for why a worktree the config
/// names is no longer the repo's to keep by then.
///
/// The new text is written to a file of its own and renamed over `config`,
/// rather than written where `config` currently points.
///
/// `.git` is part of whatever a repo was when it arrived — a tarball, a shared
/// directory, a copy someone handed over — so `config` need not be a file of
/// the repo's own. A symlink there is read and written straight through, and a
/// hard link shares its bytes with everything else linked to it, so an
/// in-place write landed on a file anywhere the user could write: `workset
/// drop` appended `[core] bare = true` to it, and the `workset restore` that
/// followed rewrote it again with `bare = false`. Pointed at the user's
/// `~/.gitconfig` that is `core.bare = true` set globally, which leaves every
/// non-bare repository on the machine answering "this operation must be run in
/// a work tree". A link is also the one write a drop makes that
/// [`Workspace::drop_repo`]'s containment check can't see, because the path it
/// resolves names the link and not its target.
///
/// A rename replaces the directory entry, so neither kind of link is followed
/// and nothing outside the git directory is touched. The repo keeps the config
/// it was reading — the text that comes back is what was there, plus the
/// `core.bare` change — as a file of its own; a link that was deliberate is
/// severed, which is what moving a git directory into the library would do to
/// a relative one anyway.
///
/// It also makes the rewrite atomic: a drop interrupted partway through can no
/// longer leave the repo it is about to move into the library holding a
/// truncated config, which is where its remotes are.
fn set_bare_in_config(git_dir: &Path, bare: bool) -> Result<()> {
    rewrite_config(git_dir, "config", |config| {
        edited_config(config, Some(bare))
    })?;

    // `extensions.worktreeConfig` splits a repository's config in two, and the
    // second file carries `core.worktree` just as well as the first — so it
    // has to lose the key too, or the repo that comes back out of the library
    // still names a worktree somewhere else and every status check after the
    // restore reads that directory instead of the one in the workspace.
    if git_dir.join("config.worktree").is_file() {
        rewrite_config(git_dir, "config.worktree", |config| {
            edited_config(config, None)
        })?;
    }
    Ok(())
}

/// Replace one of the git directory's config files with `rewrite` applied to
/// its text; see [`set_bare_in_config`] for why the write goes through a
/// rename rather than landing on the existing file.
fn rewrite_config(
    git_dir: &Path,
    name: &str,
    rewrite: impl FnOnce(&gix::bstr::BStr) -> Result<gix::bstr::BString>,
) -> Result<()> {
    use std::io::Write;

    // Read as bytes rather than as text: a config value is a path as often as
    // not, and a path is bytes. A repo whose config holds one this platform
    // can't spell in UTF-8 is still a repo to drop and restore.
    let config_path = git_dir.join(name);
    let config = std::fs::read(&config_path)?;
    let updated = rewrite(gix::bstr::BStr::new(&config))?;

    // Created exclusively, so the write can't be aimed somewhere else by a
    // link planted under this name either. `remove_file` clears a stale one
    // left by an interrupted drop — and takes the link itself, never whatever
    // it points at.
    let temp_path = git_dir.join(format!("{}.workset-new", name));
    let _ = std::fs::remove_file(&temp_path);
    let write = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .and_then(|mut file| file.write_all(&updated))
        .and_then(|()| std::fs::rename(&temp_path, &config_path));
    if let Err(e) = write {
        // Nothing reads this file but the rename that was meant to consume it
        let _ = std::fs::remove_file(&temp_path);
        return Err(e.into());
    }
    Ok(())
}

/// Check out the worktree a restored git directory describes, the way the
/// final step of a clone does: build an index from what HEAD points at and
/// write those files into `worktree`.
///
/// `git_dir` is the repository that just moved out of the library, and
/// `worktree` the directory it now sits in.
fn check_out_worktree(worktree: &Path, git_dir: &Path) -> Result<()> {
    // The repo has to stop being bare before it has a worktree to check out
    // into at all
    set_bare_in_config(git_dir, false)?;

    // Opened in isolation, and written into `worktree` rather than into
    // whatever the repository answers that its worktree is. `core.worktree`
    // in the repo's own config, a `config.worktree` beside it, or a
    // `GIT_WORK_TREE` in the environment each name a directory of their own,
    // and this checkout has exactly one directory it may write to: the one
    // the restore just made for the repo inside the workspace.
    let repo = gix::open_opts(worktree, gix::open::Options::isolated())?;
    if repo.workdir().is_none() {
        bail!("{} has no worktree to check out into", worktree.display());
    }

    // An entry the library holds without any commits checks out nothing, and
    // an empty worktree matches no index at all — not even the one the repo
    // was carrying when it was dropped, which described files that aren't
    // there.
    let Some(head) = repo.head()?.try_peel_to_id()? else {
        let _ = std::fs::remove_file(git_dir.join("index"));
        return Ok(());
    };

    let tree = head.object()?.peel_to_tree()?.id;
    let mut index = repo.index_from_tree(&tree)?;
    let mut options =
        repo.checkout_options(gix::worktree::stack::state::attributes::Source::IdMapping)?;
    options.destination_is_initially_empty = true;

    // A sparse checkout's patterns and config travel with the git directory,
    // so they still describe the worktree the user chose. Applied here, the
    // files they leave out stay out and are marked skip-worktree, as git
    // marks them; ignored, every file came back and the patterns no longer
    // matched what was on disk.
    if repo
        .config_snapshot()
        .boolean("core.sparseCheckout")
        .unwrap_or(false)
        && let Some(patterns) = gix::worktree::sparse::read_patterns(repo.git_dir())?
    {
        gix::worktree::sparse::apply_patterns(
            &mut index,
            &patterns,
            &repo.git_dir().join("info/sparse-checkout"),
            repo.config_snapshot()
                .boolean("core.sparseCheckoutCone")
                .unwrap_or(false),
            if options.fs.ignore_case {
                gix::glob::pattern::Case::Fold
            } else {
                gix::glob::pattern::Case::Sensitive
            },
        )?;
    }

    gix::worktree::state::checkout(
        &mut index,
        worktree.to_owned(),
        repo.objects.clone().into_arc()?,
        &gix::progress::Discard,
        &gix::progress::Discard,
        &std::sync::atomic::AtomicBool::new(false),
        options,
    )?;

    // The index is what tells every later status check that the worktree
    // matches the commit it was checked out from; without it the whole
    // worktree reads as untracked. It is written with the permissions the
    // repo's `core.sharedRepository` asks for, as git would write it.
    index.write(Default::default(), repo.refs.shared_repository_permissions)?;
    Ok(())
}

/// Check every initialized submodule of the repo at `worktree` back out of
/// its git directory, and theirs in turn, the way `git submodule update`
/// would without fetching anything.
///
/// A submodule's git directory lives under the parent's `.git/modules`, so it
/// travels into the library and back with the parent; its checkout is part of
/// the parent's worktree, which a drop deletes and [`check_out_worktree`]
/// brings back only as the empty directory a gitlink checks out to. Without
/// this the restored repo read as clean while every submodule sat empty and
/// uninitialized, and the first sign was a build that couldn't find its
/// sources.
///
/// Each submodule is checked out at its own `HEAD` — what the user had there
/// when the repo was dropped — and a submodule that was never initialized
/// (no git directory) is left empty, as it was. This is best effort: the
/// parent is already restored, so a submodule that can't be checked out is
/// logged and left empty rather than failing the restore.
fn check_out_submodules(worktree: &Path) {
    let repo = match gix::open_opts(worktree, gix::open::Options::isolated()) {
        Ok(repo) => repo,
        Err(e) => {
            warn!(repo = %worktree.display(), error = %e, "Failed to open repository for its submodules");
            return;
        }
    };
    let submodules = match repo.submodules() {
        Ok(Some(submodules)) => submodules,
        Ok(None) => return,
        Err(e) => {
            warn!(repo = %worktree.display(), error = %e, "Failed to read submodules");
            return;
        }
    };
    for submodule in submodules {
        match check_out_submodule(worktree, &submodule) {
            Ok(Some(checkout)) => check_out_submodules(&checkout),
            Ok(None) => {}
            Err(e) => {
                warn!(repo = %worktree.display(), submodule = %submodule.name(), error = %e, "Failed to check out submodule");
            }
        }
    }
}

/// Check one submodule of the repo at `worktree` out of its git directory,
/// returning where it was checked out, or `None` if there was nothing to do.
fn check_out_submodule(worktree: &Path, submodule: &gix::Submodule<'_>) -> Result<Option<PathBuf>> {
    // Validated by gix: a name can't climb out of `.git/modules`
    let git_dir = submodule.git_dir()?;
    if !git_dir.join("HEAD").is_file() {
        // Never initialized, so there is nothing to check out from
        return Ok(None);
    }

    // Validated by gix too, as relative and staying inside the worktree
    let path = gix::path::from_bstring(submodule.path()?)?;
    let checkout = worktree.join(&path);

    // Only the empty directory the parent's checkout made for the gitlink is
    // the submodule's to fill. Anything else — no directory, a file, a link,
    // a directory with something in it — is not a checkout of this submodule,
    // and a path that resolves outside the worktree through a link the
    // parent's checkout wrote is somewhere this restore may not write.
    let is_empty_dir = std::fs::symlink_metadata(&checkout).is_ok_and(|m| m.is_dir())
        && std::fs::read_dir(&checkout).is_ok_and(|mut entries| entries.next().is_none());
    if !is_empty_dir {
        return Ok(None);
    }
    let real_checkout = std::fs::canonicalize(&checkout)?;
    if !real_checkout.starts_with(std::fs::canonicalize(worktree)?) {
        bail!("{} leads outside the repository", path.display());
    }

    // The `.git` file `git submodule update` writes: relative, so the repo
    // keeps working wherever the workspace is moved. A nested submodule's git
    // directory is inside its parent submodule's, not below its checkout, so
    // the way there is worked out from where both really are.
    let real_git_dir = std::fs::canonicalize(&git_dir)?;
    let common = real_checkout
        .ancestors()
        .find(|ancestor| real_git_dir.starts_with(ancestor))
        .ok_or_else(|| {
            anyhow!(
                "{} shares no directory with its checkout",
                git_dir.display()
            )
        })?;
    let mut target = PathBuf::new();
    for _ in real_checkout.strip_prefix(common)?.components() {
        target.push("..");
    }
    target.push(real_git_dir.strip_prefix(common)?);
    std::fs::write(
        checkout.join(".git"),
        format!("gitdir: {}\n", target.display()),
    )?;

    if let Err(e) = check_out_worktree(&checkout, &git_dir) {
        // Back to the empty directory it was, rather than a `.git` file
        // pointing at a checkout that never happened
        let _ = std::fs::remove_dir_all(&checkout);
        let _ = std::fs::create_dir(&checkout);
        return Err(e);
    }
    Ok(Some(checkout))
}

/// Whether the user spelled `pattern` as a path — absolute, or starting with
/// `./` or `../` — and so said where in the filesystem to look, rather than
/// giving a `[provider]/<path>` pattern to match.
pub fn spelled_as_path(pattern: &str) -> bool {
    Path::new(pattern).is_absolute()
        || matches!(
            Path::new(pattern).components().next(),
            Some(Component::CurDir | Component::ParentDir)
        )
}

/// Where `path` points, resolved through the filesystem for as long as it
/// exists. The first component that doesn't is kept verbatim along with
/// everything after it: past a missing directory there is nothing for `..` to
/// climb out of, so it is left in place rather than folded away, and a caller
/// confining the result to the workspace refuses it.
fn locate(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    let mut components = path.components();
    while let Some(component) = components.next() {
        let next = resolved.join(component);
        match next.canonicalize() {
            Ok(real) => resolved = real,
            Err(_) => {
                resolved = next;
                resolved.extend(components);
                break;
            }
        }
    }
    resolved
}

/// Repository status information
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoStatus {
    /// Repository is clean (has commits, no changes, no unpushed)
    Clean,
    /// Repository has uncommitted changes or untracked files
    Dirty,
    /// Repository has no commits yet, and nothing uncommitted either: there is
    /// no work in it that only exists here. A commit-less repo that does hold
    /// uncommitted work is [`Dirty`](Self::Dirty), because that is the fact
    /// that matters to anything destructive.
    NoCommits,
    /// Repository holds commits no remote has (but is otherwise clean).
    ///
    /// Any ref counts, not just the checked-out branch: a branch `git
    /// checkout` left behind, and a stash, hold commits that exist nowhere
    /// else just as much as HEAD does.
    Unpushed,
    /// The repository couldn't be read, so what it holds is unknown. It may be
    /// full of work that exists nowhere else.
    ///
    /// gix doesn't read every repository git can write: a repo created with
    /// `--object-format=sha256` has a config gix refuses outright, and one
    /// created with `--ref-format=reftable` (git 2.45+) opens but yields
    /// nothing for HEAD or for the worktree status. Both are ordinary
    /// repositories to git, and both land here.
    ///
    /// This is deliberately *not* [`NoCommits`](Self::NoCommits): reporting an
    /// unreadable repo as empty told `drop` that moving its git directory
    /// away and deleting its worktree lost nothing, and it deleted
    /// uncommitted work that existed nowhere else.
    Unknown,
}

/// Why a repository was left in the workspace instead of being dropped
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropBlocker {
    /// Work that exists nowhere but this worktree, which `--force` discards
    Outstanding(RepoStatus),

    /// A `--delete` of a repo whose commits were never published: it has
    /// history, but no remote-tracking ref at all (no remote, or one nothing
    /// was ever fetched from). Such a repo reads as clean, because there is
    /// nothing to measure "unpushed" against, and a plain drop loses nothing
    /// since the library keeps its git directory. Deleting it, though, removes
    /// the only copy of every commit in it, which is what `--force` is for.
    Unpublished,

    /// A `--delete` of a repo one of whose submodules holds commits none of
    /// the submodule's remotes have: a branch made inside the submodule, a
    /// stash, or a commit HEAD has since moved off. A submodule's git
    /// directory lives under the parent's `.git/modules`, so the parent's
    /// own status never sees them, and a plain drop keeps them in the
    /// library along with the rest of `.git`. Deleting the parent deletes
    /// the only copy, which is what `--force` is for.
    SubmoduleUnpublished,

    /// The library already holds a repository at this path: one dropped
    /// earlier, and since replaced in the workspace by a `git clone` or
    /// `git init` of its own rather than a `workset restore`. Storing this
    /// one would delete that one, branches, stashes and unpushed commits
    /// included, and nothing about *this* repo's status says whether the
    /// stored one held anything worth keeping. `--force` replaces it.
    InLibrary,

    /// The library holds repos below this path, so the path is a directory
    /// of entries there rather than one entry. Storing this repo makes room
    /// for its git directory by removing whatever the library has at the
    /// path, which is every one of those repos. `--force` can't decide that,
    /// since what it would discard are other repos, not anything of this one.
    LibraryHoldsReposBelow,

    /// A repo the library holds sits at a directory above this path. This
    /// repo's git directory would be moved inside that repo's git directory,
    /// where the library listing never looks. Restoring that repo would then
    /// carry this one into its `.git` with it.
    UnderLibraryEntry,

    /// The repo doesn't own its git directory: `.git` is a file holding
    /// `gitdir: <path>`, which is how git writes a linked worktree (`git
    /// worktree add`) and a submodule. The library holds git directories, so
    /// there is none here to store, and deleting the directory would leave the
    /// repository that does own it holding a registration for a worktree
    /// that's gone.
    BorrowedGitDir,

    /// `.git` is a symlink, which git accepts as a repository: the git
    /// directory is whatever the link points at, which is not in this repo
    /// and need not even be in the workspace.
    ///
    /// This is the same statement `BorrowedGitDir` makes — my git directory
    /// lives elsewhere — written with a filesystem link instead of a
    /// `gitdir:` file, and a drop has no more to work with here. A rename
    /// moves the *link*, so the library would hold a pointer rather than the
    /// repo, while everything the git directory holds stays where it is,
    /// still shared with every other working tree pointing at it.
    LinkedGitDir,

    /// The main worktree of this many live linked worktrees. Its git directory
    /// is the one they all point at, so moving it into the library (or
    /// deleting it) leaves every one of them pointing at a gitdir that isn't
    /// there any more.
    MainWorktree(usize),

    /// This many other repos, in the workspace or the library, read objects
    /// out of this repo's git directory through `objects/info/alternates`:
    /// what `git clone --shared` and `git clone --reference` leave behind.
    /// They hold no copy of what they borrow, so moving the git directory
    /// into the library leaves each of them unreadable ("bad object HEAD"),
    /// and deleting it destroys their history for good. What would be lost
    /// is theirs, not this repo's, so `--force` can't decide it.
    LentObjects(usize),
}

impl DropBlocker {
    /// What the user should do about it, if anything can be done at all
    pub fn remedy(&self) -> &'static str {
        match self {
            Self::Outstanding(_) => "use --force to drop anyway",
            Self::Unpublished | Self::SubmoduleUnpublished => {
                "use --force to delete anyway, or drop it without --delete"
            }
            Self::InLibrary => {
                "use --force to replace the library's copy, or --delete to discard this one"
            }
            Self::LibraryHoldsReposBelow => {
                "restore those repos first, or use --delete to discard this one"
            }
            Self::UnderLibraryEntry => {
                "move this repo to another path, or use --delete to discard it"
            }
            Self::BorrowedGitDir => "drop that repository instead",
            Self::LinkedGitDir => "replace the link with the git directory it points at",
            Self::MainWorktree(1) => "remove it with 'git worktree remove' first",
            Self::MainWorktree(_) => "remove them with 'git worktree remove' first",
            Self::LentObjects(1) => {
                "run 'git repack -a -d' in it and delete its objects/info/alternates first"
            }
            Self::LentObjects(_) => {
                "run 'git repack -a -d' in each and delete their objects/info/alternates first"
            }
        }
    }
}

impl std::fmt::Display for DropBlocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Outstanding(RepoStatus::Dirty) => f.write_str("uncommitted changes"),
            Self::Outstanding(RepoStatus::Unpushed) => f.write_str("unpushed commits"),
            Self::Outstanding(RepoStatus::Unknown) => f.write_str("unreadable repository"),
            // drop only ever blocks on the three statuses above
            Self::Outstanding(_) => f.write_str("outstanding changes"),
            Self::Unpublished => f.write_str("no remote has its commits"),
            Self::SubmoduleUnpublished => f.write_str("a submodule holds unpushed commits"),
            Self::InLibrary => f.write_str("the library already holds a repo at this path"),
            Self::LibraryHoldsReposBelow => f.write_str("the library holds repos under this path"),
            Self::UnderLibraryEntry => {
                f.write_str("the library holds a repo at a directory above this path")
            }
            Self::BorrowedGitDir => f.write_str("git directory belongs to another repository"),
            Self::LinkedGitDir => f.write_str("git directory is a symlink to somewhere else"),
            Self::MainWorktree(1) => f.write_str("git directory shared with 1 linked worktree"),
            Self::MainWorktree(count) => {
                write!(f, "git directory shared with {} linked worktrees", count)
            }
            Self::LentObjects(1) => f.write_str("1 other repo borrows its objects"),
            Self::LentObjects(count) => write!(f, "{} other repos borrow its objects", count),
        }
    }
}

/// The outcome of a drop, so the caller can report it to the user
#[derive(Debug, Default)]
pub struct DropReport {
    /// Workspace-relative paths of the repos that were dropped
    pub dropped: Vec<String>,

    /// Repos left where they are, each with what blocked the drop
    pub skipped: Vec<(String, DropBlocker)>,
}

impl DropReport {
    /// Whether nothing was dropped and nothing was skipped, which means the
    /// pattern matched no repository at all
    pub fn is_empty(&self) -> bool {
        self.dropped.is_empty() && self.skipped.is_empty()
    }
}

/// Whether `git worktree` has left this repo in a shape a drop would damage,
/// either because its git directory isn't its own or because other worktrees
/// are using it.
///
/// The workspace walk reports anything with a `.git` in it, and the two
/// ends of a `git worktree add` both qualify, so both end up as repos of the
/// workspace that `drop` will act on. Neither is a repo the library can hold
/// on its own: one half has no git directory and the other half's git
/// directory is shared.
fn worktree_blocker(repo: &Path) -> Option<DropBlocker> {
    // What `.git` *is* decides whether there's a repo here the library can
    // hold, so it is stat'd without following links: a symlink is not the
    // directory it points at, and `is_file`/`is_dir` can't tell the two apart.
    let git_path = repo.join(".git");
    let Ok(git_kind) = std::fs::symlink_metadata(&git_path).map(|m| m.file_type()) else {
        // Nothing there to classify, which the workspace walk doesn't
        // report, so the `.git` went away between the walk and now. Not a
        // shape of repo to refuse — the drop runs into the same missing
        // directory a moment later and says so — and refusing it here would
        // name a blocker that isn't one.
        return None;
    };

    // A repo that owns its history has a `.git` directory. A linked worktree
    // and a submodule have a `.git` *file* holding `gitdir: <path>` instead,
    // and that path is inside the repository the git directory belongs to.
    // Storing one in the library reads `<worktree>/.git/config` through that
    // file and fails with a bare ENOTDIR, which in a `workset drop` with no
    // pattern abandoned the whole request; `--delete` skips the library and
    // deletes the worktree while the owner keeps its registration.
    if git_kind.is_file() {
        return Some(DropBlocker::BorrowedGitDir);
    }

    // The third shape: `.git` is a symlink to a git directory, which git
    // reads as an ordinary repository. Everything a drop does to a `.git`
    // follows that link out of the repo — and, since the link may point
    // anywhere, out of the workspace that `drop_repo`'s containment check
    // just established:
    //
    //   * `store_in_library` writes `core.bare = true` into the *pointed-at*
    //     git directory, which leaves every working tree using it with
    //     "fatal: this operation must be run in a work tree"
    //   * the rename that follows moves the link and not the directory, so
    //     the library ends up holding a pointer to a git directory that is
    //     still in use somewhere else, and `restore` hands back a worktree
    //     wired to it rather than one of its own
    //   * the worktree is then deleted, including anything `--force` was used
    //     to discard, with nothing in the library that can bring it back
    //
    // A link is no more outstanding work than a `gitdir:` file is, so this is
    // checked ahead of `force` as well.
    if git_kind.is_symlink() {
        return Some(DropBlocker::LinkedGitDir);
    }

    // The other half: the git directory under a main worktree is the one every
    // linked worktree reads its objects and refs from. Moving it into the
    // library breaks each of them in place — `git status` there reports "not a
    // git repository", and because nothing can be read out of them any more
    // they turn into "no commits" rows, the status that tells `drop` a repo is
    // empty and safe to consume.
    match live_linked_worktrees(&git_path) {
        0 => None,
        count => Some(DropBlocker::MainWorktree(count)),
    }
}

/// How many linked worktrees are still using the given git directory.
///
/// git registers each one as `<git-dir>/worktrees/<name>/`, whose `gitdir`
/// file holds the path of that worktree's own `.git` file. Once the worktree
/// is gone, so is the path in it: that's the stale registration `git worktree
/// prune` collects, and nothing points here through it, so only the live ones
/// are counted.
fn live_linked_worktrees(git_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(git_dir.join("worktrees")) else {
        return 0;
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("gitdir"))
                .is_ok_and(|gitdir| Path::new(gitdir.trim()).exists())
        })
        .count()
}

/// The object directory of a repo the workspace walk found
fn objects_dir(repo: &Path, kind: RepoKind) -> PathBuf {
    match kind {
        RepoKind::Worktree => repo.join(".git").join("objects"),
        RepoKind::Bare => repo.join("objects"),
    }
}

/// How many alternates deep git follows a chain of borrowed object
/// directories before it stops reading them
const MAX_ALTERNATE_DEPTH: usize = 5;

/// Every object directory that the one at `objects` reads objects from besides
/// itself, resolved to its canonical path: the entries of its
/// `info/alternates`, and theirs in turn, the way git reads them. A relative
/// entry is relative to the object directory naming it — for `objects`
/// itself, to `resolve_from`, which is where that directory will be when
/// git next reads it (see [`Workspace::object_loans`]). An entry that doesn't
/// resolve names nothing anyone could take away, so it is left out.
fn borrowed_object_dirs(objects: &Path, resolve_from: &Path) -> Vec<PathBuf> {
    let mut borrowed: Vec<PathBuf> = Vec::new();
    let mut pending = vec![(objects.to_path_buf(), 0)];
    while let Some((dir, depth)) = pending.pop() {
        if depth > MAX_ALTERNATE_DEPTH {
            continue;
        }
        let Ok(alternates) = std::fs::read_to_string(dir.join("info").join("alternates")) else {
            continue;
        };
        let base = if depth == 0 { resolve_from } else { &dir };
        for line in alternates.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(lender) = resolve_path(&base.join(line))
                && !borrowed.contains(&lender)
            {
                borrowed.push(lender.clone());
                pending.push((lender, depth + 1));
            }
        }
    }
    borrowed
}

/// `path` resolved to the canonical path of what it names, the way the kernel
/// would resolve it, except that it may pass through directories that don't
/// exist yet: a `..` after one of those just steps back out of it. That is
/// how a relative alternates entry of a library entry has to be read, from
/// the workspace directory the entry is restored to and which isn't there
/// while it sits in the library.
fn resolve_path(path: &Path) -> Option<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                if let Ok(real) = std::fs::canonicalize(&resolved) {
                    resolved = real;
                }
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            other => resolved.push(other),
        }
    }
    std::fs::canonicalize(resolved).ok()
}

/// One repo that reads objects out of other repos' git directories: its own
/// object directory, and every one it borrows from, all canonical
struct ObjectLoan {
    borrower: PathBuf,
    lenders: Vec<PathBuf>,
}

/// How many of `loans` are taken out against anything under the worktree at
/// `repo`: the repos outside it that would lose objects if it went away.
///
/// Its own `.git/objects` is not the only object directory a drop takes with
/// it. A submodule's git directory sits under `.git/modules`, and `git clone
/// --shared` or `--reference` pointed at the submodule's checkout borrows from
/// there, so every lender inside the repo counts. A borrower inside the repo
/// goes wherever the repo goes and isn't counted.
fn borrowers_of(repo: &Path, loans: &[ObjectLoan]) -> usize {
    let Ok(repo) = std::fs::canonicalize(repo) else {
        return 0;
    };
    loans
        .iter()
        .filter(|loan| {
            !loan.borrower.starts_with(&repo)
                && loan.lenders.iter().any(|lender| lender.starts_with(&repo))
        })
        .count()
}

/// How many repos [`scan_repos`] keeps in flight per core.
///
/// A repo scan is not a core grinding on numbers: it is a walk that asks the
/// kernel for a directory's entries, waits, stats what came back, waits again.
/// A worker is off the CPU for a good part of its repo, and with one worker
/// per core the core it was running on has nothing else to pick up and idles
/// until the walk comes back — which is why scanning a workspace on every core
/// came out well short of the speedup the core count promised. A second repo
/// in flight per core is what gives each core something to run while the first
/// one is waiting on the disk.
///
/// Two, and not more, because the point is covering the wait rather than
/// racing: past that the walks start competing for the same cores and the
/// cache they warmed, and the gain flattens out and then reverses.
const WORKERS_PER_CORE: usize = 2;

/// Scan every repo in `repos` with `scan` on a pool of worker threads, and
/// return what `scan` produced in the order the repos were given.
///
/// A repo is whatever the caller needs to identify one — a path, or a row
/// already carrying the name and tree position the UI gave it — so this is
/// the one worker pool every repo scan in workset runs on.
///
/// Scanning a repo means walking its whole worktree: the index-to-worktree
/// comparison every status check starts with stats each tracked file, and the
/// directory walk that finds untracked files reads each directory. That is the
/// bulk of the work behind `workset list`, `workset status` and the shell
/// completions, and done one repo after another it takes the sum of every
/// repo's walk while the rest of the machine idles. The walks don't depend on
/// each other at all — each one reads one repo and writes nothing.
///
/// Each worker is also told how many threads it may use for its own walk, so
/// the walks share the cores rather than each one claiming all of them: gix
/// spreads a single repo's comparison over every core by default, which is
/// right for the one-repo workspace and, with a worker per core, means cores²
/// threads spawned for the work of one. A workspace holding fewer repos than
/// the pool has room for keeps that parallelism, because the share is the
/// cores divided by the workers actually started — and never less than the one
/// thread a worker needs to get its repo walked at all.
pub fn scan_repos<R, T, F>(repos: &[R], scan: F) -> Vec<T>
where
    R: Sync,
    F: Fn(&R) -> T + Send + Sync,
    T: Send,
{
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let workers = (cores * WORKERS_PER_CORE).min(repos.len());
    if workers <= 1 {
        return repos.iter().map(&scan).collect();
    }

    let next = std::sync::atomic::AtomicUsize::new(0);
    let scan = &scan;
    let mut scanned: Vec<(usize, T)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..workers)
            .map(|_| {
                let next = &next;
                scope.spawn(move || {
                    limit_status_walk_threads((cores / workers).max(1));
                    let mut scanned = Vec::new();
                    loop {
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(repo) = repos.get(index) else {
                            break;
                        };
                        scanned.push((index, scan(repo)));
                    }
                    scanned
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| match worker.join() {
                Ok(scanned) => scanned,
                // A worker that panicked scanned an unknown subset, so there is
                // no partial answer to report: fail the way the serial scan
                // this replaced would have.
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    });

    // Callers show this list to someone, and the order they gave is the order
    // they want it back in — the walks finish in whatever order the repos
    // happen to take
    scanned.sort_by_key(|(index, _)| *index);
    scanned.into_iter().map(|(_, scanned)| scanned).collect()
}

thread_local! {
    /// How many threads a status walk on this thread may use, or 0 to let gix
    /// decide (one per core). See [`scan_repos`].
    static STATUS_WALK_THREADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Limit the status walks run on this thread to `threads` threads of their
/// own, because this thread is sharing the machine with other repo scans.
pub fn limit_status_walk_threads(threads: usize) {
    STATUS_WALK_THREADS.set(threads);
}

/// The status of a repo whose worktree is known to hold nothing uncommitted:
/// whether it holds commits no remote does, and failing that what HEAD says
/// about its history.
///
/// Both entry points below answer the worktree question first, and in
/// different ways — [`check_repo_status`] stops at the first change it finds,
/// [`check_repo_status_and_modification_time`] walks them all so it can date
/// the row — but what they do with a clean worktree is the same ladder. It is
/// written once because `drop` consumes a repo on the strength of these three
/// statuses, and two copies of that decision are two chances for them to
/// disagree about when a repo is safe to take.
fn clean_worktree_status(repo: &gix::Repository) -> RepoStatus {
    // Which commits the repo holds that no remote does is a question about
    // its refs, not about the one HEAD happens to point at, so it is asked
    // before HEAD is looked at at all
    match unpublished_work(repo) {
        Unpublished::Some => RepoStatus::Unpushed,
        Unpublished::Unreadable => RepoStatus::Unknown,
        // A detached HEAD has history just like a branch does, so the only
        // question left is whether HEAD has any at all. HEAD that can't be
        // read (a reftable repo, for one) is no more "no commits" than it is
        // clean.
        Unpublished::None => match repo.head() {
            Ok(head) if head.is_unborn() => RepoStatus::NoCommits,
            Ok(_) => RepoStatus::Clean,
            Err(_) => RepoStatus::Unknown,
        },
    }
}

/// Check repository status (commits, changes, unpushed) in a single pass.
///
/// Never fails: a repo that can't be read is [`RepoStatus::Unknown`].
pub fn check_repo_status(repo_path: &Path) -> RepoStatus {
    let Some(repo) = open_repo(repo_path) else {
        return RepoStatus::Unknown;
    };
    // Dirtiness is checked before the first commit is looked for, because a
    // repo without commits still holds whatever is staged or untracked in its
    // worktree, and that work exists nowhere but here: no commit, no remote,
    // nothing the library would keep. Reporting it as NoCommits told `drop` it
    // was safe to move the git directory away and delete the worktree.
    match has_uncommitted_work(&repo, repo_path) {
        Some(true) => RepoStatus::Dirty,
        // A status that couldn't be read is not a repo without changes
        None => RepoStatus::Unknown,
        Some(false) => clean_worktree_status(&repo),
    }
}

/// Check repository status and get modification time in a single repo open
/// and a single worktree scan. Like [`check_repo_status`], never fails.
pub fn check_repo_status_and_modification_time(
    repo_path: &Path,
) -> (RepoStatus, Option<std::time::SystemTime>) {
    let Some(repo) = open_repo(repo_path) else {
        return (RepoStatus::Unknown, None);
    };

    let (readable, dirty_time) = dirty_files_time(&repo, repo_path);
    if !readable {
        // Nothing may conclude from an unreadable worktree that it holds no
        // work, least of all `drop`
        return (RepoStatus::Unknown, None);
    }

    if let Some(dirty_time) = dirty_time {
        // For dirty repos, use the max of last commit time and dirty file
        // times. A repo without commits has no commit time, only the files'.
        let commit_time = get_last_commit_time(&repo).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        return (RepoStatus::Dirty, Some(commit_time.max(dirty_time)));
    }

    let status = clean_worktree_status(&repo);
    // A repo with no commits — and one whose refs couldn't be read at all —
    // has no timestamp to report, so callers don't render a spurious "56y
    // ago" from the UNIX epoch.
    let time = match status {
        RepoStatus::Clean | RepoStatus::Unpushed => get_last_commit_time(&repo).ok(),
        RepoStatus::Dirty | RepoStatus::NoCommits | RepoStatus::Unknown => None,
    };
    (status, time)
}

/// Open a repository to read the status of the worktree at `repo_path`,
/// logging and returning None when it can't be opened — or when the worktree
/// it would report on is not the directory at `repo_path`.
fn open_repo(repo_path: &Path) -> Option<gix::Repository> {
    let repo = match gix::open(repo_path) {
        Ok(repo) => repo,
        Err(e) => {
            warn!(
                path = %repo_path.display(),
                error = %e,
                "Failed to open repository"
            );
            return None;
        }
    };

    // A status answers "what is in this directory that exists nowhere else",
    // and `drop` consumes the directory on the strength of the answer. So the
    // worktree the status walked has to be the directory being asked about:
    // `core.worktree` in the repo's own config names another one, git and gix
    // both honour it, and `.git` is part of whatever a repo was when it
    // arrived — a tarball, a shared directory, a copy someone handed over —
    // so the key need not be one the user ever set.
    //
    // A repo carrying one reported the state of the directory the key named.
    // Pointed at an empty directory it read "clean", and the drop that
    // followed deleted the uncommitted work in the workspace directory
    // instead: the one thing a status exists to prevent. There is nothing to
    // report about a repo workset can't read the worktree of, which is what
    // [`RepoStatus::Unknown`] says and what `drop` refuses on.
    if !repo
        .workdir()
        .is_some_and(|workdir| is_same_dir(workdir, repo_path))
    {
        warn!(
            path = %repo_path.display(),
            workdir = ?repo.workdir(),
            "Repository's worktree is not the directory it sits in"
        );
        return None;
    }
    Some(repo)
}

/// Whether both paths name the same directory on disk.
///
/// Compared on canonical paths, because the same directory has many
/// spellings: a workspace reached through a symlink, a relative path, a `..`
/// on the way. A path that can't be resolved at all — the worktree a config
/// names need not exist — names no directory, and so matches nothing.
fn is_same_dir(one: &Path, other: &Path) -> bool {
    match (std::fs::canonicalize(one), std::fs::canonicalize(other)) {
        (Ok(one), Ok(other)) => one == other,
        _ => false,
    }
}

/// What a repository holds that no remote of its own does
enum Unpublished {
    /// Nothing: every commit the repo holds is on a remote, or the repo has
    /// no remote state to compare against
    None,
    /// At least one commit, so there is work here that exists nowhere else
    Some,
    /// The refs couldn't be read, so what the repo holds is unknown
    Unreadable,
}

/// Find out whether a repository holds commits that none of its remotes have:
/// the work a `drop --delete` destroys, and the work a plain drop takes out of
/// sight into the library.
///
/// Every local branch is asked about, not just the checked-out one. A branch
/// `git checkout` left behind holds its commits just as firmly as HEAD's does,
/// and nothing else in the workspace mentions them — which is how `drop
/// --delete` used to report a repo clean and delete the only copy of a feature
/// branch with it. The stash is included for the same reason: its commits hang
/// off `refs/stash` and no branch at all.
///
/// Remote-tracking refs are what "no remote has it" is measured against, so a
/// commit reachable from one of them is published, however far behind the ref
/// is — a merged branch left pointing into history is not unpushed work. A
/// repo with no remote-tracking refs at all (no remote, or a remote nothing
/// was ever fetched from) has nothing to measure against, and reporting every
/// local-only repo as unpushed would say nothing about any of them, so those
/// report [`Unpublished::None`] as they always have.
fn unpublished_work(repo: &gix::Repository) -> Unpublished {
    let Ok(references) = repo.references() else {
        // Refs that can't be read may name anything, and nothing may conclude
        // from that the repo holds no work
        return Unpublished::Unreadable;
    };
    let (Ok(remotes), Ok(locals)) = (references.remote_branches(), references.local_branches())
    else {
        return Unpublished::Unreadable;
    };

    // Everything the repo's remotes are known to hold. `refs/remotes/<remote>/HEAD`
    // is symbolic and names another of these, so skipping it loses nothing.
    let published: Vec<gix::ObjectId> = remotes
        .filter_map(|reference| Some(reference.ok()?.try_id()?.detach()))
        .collect();
    if published.is_empty() {
        debug!("No remote-tracking refs to compare against");
        return Unpublished::None;
    }

    let mut local = Vec::new();
    for reference in locals {
        let Ok(reference) = reference else {
            return Unpublished::Unreadable;
        };
        if let Some(id) = reference.try_id() {
            local.push(id.detach());
        }
    }
    // A stash is reachable from this ref and nothing else
    if let Ok(stash) = repo.find_reference("refs/stash")
        && let Some(id) = stash.try_id()
    {
        local.push(id.detach());
    }
    // A detached HEAD is a commit the repo holds like any other: mid-rebase,
    // mid-bisect, or just committed onto without a branch
    if let Ok(head) = repo.head_id() {
        local.push(head.detach());
    }

    // The tip of a branch that was pushed is published along with all of its
    // history, so the common case is settled without reading a commit
    if local.iter().all(|id| published.contains(id)) {
        return Unpublished::None;
    }

    // What's left needs the graph: a tip that isn't a remote's own tip may
    // still be inside the history one of them holds. Hiding the published tips
    // leaves the walk yielding exactly the commits that are reachable from a
    // local ref and from no remote-tracking ref, so one commit out of it is
    // enough of an answer.
    let walk = repo
        .rev_walk(local)
        .sorting(gix::revision::walk::Sorting::ByCommitTime(
            gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
        ))
        .with_hidden(published)
        .all();
    match walk.map(|mut walk| walk.next()) {
        Ok(None) => Unpublished::None,
        Ok(Some(Ok(_))) => Unpublished::Some,
        // History that can't be walked can't vouch for anything in it, and a
        // repo that may be holding the only copy of something is not clean
        Ok(Some(Err(e))) | Err(e) => {
            warn!(error = %e, "Failed to walk for unpublished commits");
            Unpublished::Unreadable
        }
    }
}

/// Whether any remote is known to hold some of this repository's history: it
/// has at least one remote-tracking ref pointing at a commit. A repo without
/// one has nothing [`unpublished_work`] can measure against, so every commit
/// in it may exist nowhere else. A repo that can't be read is not vouched for.
fn has_published_history(repo_path: &Path) -> bool {
    let Some(repo) = open_repo(repo_path) else {
        return false;
    };
    let Ok(references) = repo.references() else {
        return false;
    };
    let Ok(mut remotes) = references.remote_branches() else {
        return false;
    };
    remotes.any(|reference| reference.ok().and_then(|r| r.try_id()).is_some())
}

/// Whether a submodule git directory under `modules` (a repo's
/// `.git/modules`, or a submodule's own, for nested submodules) holds commits
/// none of that submodule's remotes have — or can't be read well enough to
/// say it doesn't.
///
/// A submodule's git directory is named after the submodule, and a name may
/// contain slashes, so a directory that isn't a git directory itself is
/// searched for ones below it. Nothing here follows symlinks: what a drop
/// deletes is what is physically inside `.git`.
fn modules_hold_unpublished_work(modules: &Path) -> bool {
    let entries = match std::fs::read_dir(modules) {
        Ok(entries) => entries,
        // No submodule was ever initialized here
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        // A directory that can't be listed may hold anything
        Err(_) => return true,
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let held = if path.join("HEAD").is_file() {
            let unpublished = match gix::open(&path) {
                Ok(submodule) => unpublished_work(&submodule),
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "Failed to open submodule");
                    Unpublished::Unreadable
                }
            };
            !matches!(unpublished, Unpublished::None)
                || modules_hold_unpublished_work(&path.join("modules"))
        } else {
            modules_hold_unpublished_work(&path)
        };
        if held {
            return true;
        }
    }
    false
}

/// Format a SystemTime as a human-readable "time ago" string
pub fn format_time_ago(time: std::time::SystemTime) -> String {
    let elapsed = match std::time::SystemTime::now().duration_since(time) {
        Ok(d) => d,
        Err(_) => {
            // Time is in the future, should not happen
            return "just now".to_string();
        }
    };

    let seconds = elapsed.as_secs();

    if seconds < 60 {
        format!("{}s", seconds)
    } else if seconds < 3600 {
        // Under 1 hour: show minutes (rounded)
        let minutes = (seconds + 30) / 60; // Round to nearest minute
        format!("{}m", minutes)
    } else if seconds < 86400 {
        // Under 1 day: show hours (rounded)
        let hours = (seconds + 1800) / 3600; // Round to nearest hour
        format!("{}h", hours)
    } else if seconds < 2_592_000 {
        // Under 30 days: show days (rounded)
        let days = (seconds + 43200) / 86400; // Round to nearest day
        format!("{}d", days)
    } else if seconds < 31_536_000 {
        // Under 1 year: show months (rounded)
        let months = (seconds + 1_296_000) / 2_592_000; // Round to nearest month
        format!("{}mo", months)
    } else {
        // Over 1 year: show years (rounded)
        let years = (seconds + 15_768_000) / 31_536_000; // Round to nearest year
        format!("{}y", years)
    }
}

/// The point in time a commit timestamp of `seconds` relative to the epoch
/// names, or None when this platform can't represent it.
///
/// A commit's time is *content*: a signed count of seconds written into the
/// commit object by whoever made it, which git neither bounds nor checks
/// against anything. A time before the epoch is what a wrong clock or an
/// importer with a bad date leaves behind — and a repo that arrived as files
/// (a tarball, a shared directory, a copy someone handed over) carries
/// whatever its objects say, chosen by whoever assembled it.
///
/// So the conversion has to be total. Casting the seconds to `u64` and adding
/// them to the epoch was not: every negative count turned into some 584
/// billion years after 1970, which `SystemTime` cannot represent and refuses
/// by panicking. One commit dated before 1970 anywhere in the workspace was
/// then enough to take down everything that reports when a repo last changed
/// — a shell completion exited 101 in the middle of a TAB.
fn commit_time(seconds: i64) -> Option<std::time::SystemTime> {
    let distance = std::time::Duration::from_secs(seconds.unsigned_abs());
    if seconds < 0 {
        std::time::SystemTime::UNIX_EPOCH.checked_sub(distance)
    } else {
        std::time::SystemTime::UNIX_EPOCH.checked_add(distance)
    }
}

/// Get the last commit time using gix
fn get_last_commit_time(repo: &gix::Repository) -> Result<std::time::SystemTime> {
    // head_commit resolves a detached HEAD too, so a repo mid-bisect or
    // mid-rebase still reports when it last changed, and fails for an unborn
    // one, which has no commit to date
    let commit = repo.head_commit()?;
    let timestamp = commit.time()?.seconds;

    // A timestamp this machine has no point in time for is a time that can't
    // be reported, which every caller already handles: the repo is listed
    // without one rather than the whole listing going down with it
    match commit_time(timestamp) {
        Some(time) => Ok(time),
        None => bail!("Commit is dated {} seconds from the epoch", timestamp),
    }
}

/// The repo's index with the skip-worktree and assume-unchanged bits cleared
/// from every entry whose file is in the worktree, or None when no entry
/// needs that and the index on disk can be walked as it is.
///
/// Both bits tell a status walk not to look at the file, which is what they
/// are for: `git update-index --skip-worktree config.local` is the usual way
/// to keep an edit to a tracked file out of `git status` for good. But that
/// edit exists nowhere but the worktree a drop deletes, so a repo whose only
/// work was hidden this way read as clean, and a plain drop — no `--force` —
/// destroyed it; the restore checked out the committed file in its place.
///
/// A sparse checkout marks the files it leaves out skip-worktree too, and
/// those are not on disk, so they keep the bit: cleared, every one of them
/// would read as deleted. A file whose path can't be represented here is
/// assumed present, so that what it holds is compared rather than trusted.
fn index_seeing_hidden_files(
    repo: &gix::Repository,
    repo_path: &Path,
) -> Result<Option<gix::index::File>> {
    use gix::index::entry::Flags;
    let hidden = Flags::SKIP_WORKTREE | Flags::ASSUME_VALID;

    let index = repo.index_or_load_from_head_or_empty()?;
    let mut index: gix::index::File = match index {
        gix::worktree::IndexPersistedOrInMemory::Persisted(index) => (**index).clone(),
        gix::worktree::IndexPersistedOrInMemory::InMemory(index) => index,
    };

    let mut changed = false;
    for (entry, path) in index.entries_mut_with_paths() {
        if !entry.flags.intersects(hidden) || entry.mode.is_sparse() {
            continue;
        }
        let present = gix::path::from_bstr(path)
            .map_or(true, |path| repo_path.join(path).symlink_metadata().is_ok());
        if present {
            entry.flags.remove(hidden);
            changed = true;
        }
    }
    Ok(changed.then_some(index))
}

/// Walk everything the repository holds that its last commit doesn't — staged
/// changes, unstaged changes and untracked files — in a single status pass,
/// calling `visit` with the worktree path of each, or None when git reports a
/// path this platform can't represent. Stops as soon as `visit` returns false,
/// so callers that only need to know whether there is any such work don't pay
/// for the rest of the walk.
///
/// Returns false when the walk couldn't be completed, in which case `visit`
/// never saw the changes the repo may well hold. Callers must not read that as
/// a repo with nothing uncommitted: that is what let `drop` delete work it
/// couldn't see.
#[must_use]
fn walk_uncommitted_changes(
    repo: &gix::Repository,
    repo_path: &Path,
    mut visit: impl FnMut(Option<PathBuf>) -> bool,
) -> bool {
    let platform = match repo.status(gix::progress::Discard) {
        Ok(p) => p,
        Err(e) => {
            warn!(
                path = %repo_path.display(),
                error = %e,
                "Failed to create status platform"
            );
            return false;
        }
    };

    let platform = match index_seeing_hidden_files(repo, repo_path) {
        Ok(None) => platform,
        Ok(Some(index)) => platform.index(gix::worktree::IndexPersistedOrInMemory::InMemory(index)),
        Err(e) => {
            warn!(
                path = %repo_path.display(),
                error = %e,
                "Failed to read the index"
            );
            return false;
        }
    };

    // One walk per core is right when this is the only walk running; it isn't
    // when a pool of workers is scanning a repo each, and then each walk takes
    // the share of the cores its worker was given.
    let platform = match STATUS_WALK_THREADS.get() {
        0 => platform,
        threads => platform.index_worktree_options_mut(|options| {
            options.thread_limit = Some(threads);
        }),
    };

    // Staged changes, unstaged changes and untracked files all come from the
    // same iterator. The HEAD-to-index half is what `into_index_worktree_iter`
    // leaves out, and leaving it out reported a repo whose only work was
    // staged — `git add` and nothing more — as holding nothing uncommitted,
    // which is exactly the work `drop --delete` destroys.
    //
    // Renames are not tracked across that half: a rename git would collapse
    // into one entry is a deletion plus an addition either way, so the
    // similarity detection would buy nothing but the time it costs.
    let iter = match platform
        .untracked_files(gix::status::UntrackedFiles::Files)
        .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
        .into_iter(Vec::new())
    {
        Ok(iter) => iter,
        Err(e) => {
            warn!(
                path = %repo_path.display(),
                error = %e,
                "Failed to check for changes"
            );
            return false;
        }
    };

    for item in iter {
        // An item that failed is a file whose state we don't know, so the walk
        // can no longer vouch for the whole worktree
        let item = match item {
            Ok(item) => item,
            Err(e) => {
                warn!(
                    path = %repo_path.display(),
                    error = %e,
                    "Failed to check a worktree entry for changes"
                );
                return false;
            }
        };

        // Both halves of the status name a path relative to the worktree: the
        // index-worktree half the entry it walked, the HEAD-index half the
        // location of the staged change (the destination, for a rewrite).
        let rela_path: &gix::bstr::BStr = match &item {
            gix::status::Item::IndexWorktree(item) => item.rela_path(),
            gix::status::Item::TreeIndex(change) => change.location(),
        };

        // An entry whose path this platform can't represent is still a change,
        // so hand it to `visit` unnamed rather than dropping it and risking
        // uncommitted work reported as none
        let path = match gix::path::from_bstr(rela_path) {
            Ok(rela_path) => Some(repo_path.join(rela_path)),
            Err(e) => {
                warn!(
                    path = %repo_path.display(),
                    rela_path = %rela_path,
                    error = %e,
                    "Changed file has a path that can't be represented"
                );
                None
            }
        };

        if !visit(path) {
            break;
        }
    }
    true
}

/// Whether the repo holds any staged change, unstaged change or untracked
/// file, or None when it couldn't be read and the answer is unknown
fn has_uncommitted_work(repo: &gix::Repository, repo_path: &Path) -> Option<bool> {
    let mut dirty = false;
    let readable = walk_uncommitted_changes(repo, repo_path, |_| {
        dirty = true;
        false
    });
    readable.then_some(dirty)
}

/// The most recent modification time among the staged, changed and untracked
/// files, or None when there is nothing uncommitted. Files that can't be
/// stat'd — a staged deletion's, for one — count as the UNIX epoch, so a repo
/// holding uncommitted work always yields some time.
///
/// The flag is false when the status couldn't be read, in which case the time
/// says nothing about what the repo holds.
fn dirty_files_time(
    repo: &gix::Repository,
    repo_path: &Path,
) -> (bool, Option<std::time::SystemTime>) {
    let mut latest = None;
    let readable = walk_uncommitted_changes(repo, repo_path, |file_path| {
        let modified = file_path
            .and_then(|file_path| {
                std::fs::metadata(&file_path)
                    .and_then(|metadata| metadata.modified())
                    .ok()
            })
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        latest = latest.max(Some(modified));
        true
    });
    (readable, latest)
}

/// Delete the directories a repo's workspace path leaves behind once the repo
/// itself is gone, walking up from `repo` and stopping at the workspace root,
/// at the library, or at the first directory that still holds something.
///
/// A repo sits at the path its remote dictates, so the directories above it
/// exist only to hold it: dropping `github.com/user/repo` left `github.com` and
/// `github.com/user` behind with nothing in them, and a clone that failed left
/// the pair it had just made for a repo that never arrived. Nothing ever
/// collected those, so a workspace accumulated an empty tree mirroring every
/// repo it had held and every name the user had mistyped — the clutter a drop
/// exists to clear.
///
/// Tidying up is not worth pulling the ground out from under the caller's
/// shell, so the current directory `cwd` and everything above it is left
/// alone: `cd github.com/user && workset drop project` empties the directory
/// it is standing in rather than removing it.
///
/// `cwd` is the caller's to supply because by the time a drop prunes, the
/// directory it names may be gone: [`std::env::current_dir`] fails for a
/// process whose working directory was deleted, and reading it here instead
/// turned a drop from inside the repo into one that pruned as if nobody were
/// standing anywhere.
fn prune_empty_dirs(root: &Path, repo: &Path, cwd: Option<&Path>) {
    let library = root.join(".workset");
    let mut candidate = Some(repo);

    while let Some(dir) = candidate {
        // Never the root or above it, and never the library: an empty library
        // is still the directory that makes this a workspace
        if dir == root || dir == library.as_path() || !dir.starts_with(root) {
            break;
        }

        // Nor the current directory or any of its parents, which the caller is
        // still standing in
        if cwd.is_some_and(|cwd| cwd.starts_with(dir)) {
            break;
        }

        match std::fs::remove_dir(dir) {
            Ok(()) => {}
            // Already gone, which the repo's own directory normally is by the
            // time a drop gets here: keep walking up to the parents it emptied
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // A directory that still holds something, or one that isn't ours
            // to remove, is where the walk ends
            Err(_) => break,
        }

        candidate = dir.parent();
    }
}

/// Delete a dropped repo's worktree at `repo`. When the caller's working
/// directory is inside the repo, `standing_in` is where, relative to `repo`
/// (empty for the repo's own directory): that directory and each one between
/// it and `repo` are emptied and kept, so the shell is left somewhere real.
///
/// `cd github.com/user/project && workset drop` removed the very directory
/// the shell was standing in. Worse, a process whose working directory is
/// gone can't name it any more, so the pruning that followed saw nobody
/// standing anywhere and took `github.com/user` and `github.com` with it,
/// leaving even `cd ..` nowhere to go. Emptying the directory instead leaves
/// the shell somewhere real, and since the directory still exists the
/// pruning above it stops right there.
///
/// Keeping only the repo's own directory was not enough: standing one level
/// further down, in `project/src`, the same drop (`workset drop ..`, or the
/// repo's path) still deleted the shell's directory, and until the user
/// noticed and left it every command run there — `workset restore` included
/// — answered "Not in a workspace", because a process whose working
/// directory is gone can't find the workspace above it either. Directories
/// holding nothing are no obstacle to a restore, which checks the repo back
/// out into them.
fn remove_worktree(repo: &Path, standing_in: Option<&Path>) -> std::io::Result<()> {
    let Some(standing_in) = standing_in else {
        return std::fs::remove_dir_all(repo);
    };
    let mut dir = repo.to_path_buf();
    let mut below = standing_in.components();
    loop {
        // The next directory down towards the shell, if there is one
        let next = below.next().map(|component| dir.join(component));
        let mut descend = None;
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            // The entry's own type, not its target's: a symlink to a directory
            // is removed as the link, never followed into what it points at
            let is_dir = entry.file_type()?.is_dir();
            if is_dir && Some(&path) == next.as_ref() {
                descend = Some(path);
            } else if is_dir {
                std::fs::remove_dir_all(path)?;
            } else {
                std::fs::remove_file(path)?;
            }
        }
        match descend {
            Some(path) => dir = path,
            None => return Ok(()),
        }
    }
}

/// Whether `path` is a directory holding nothing but directories that hold
/// nothing — what a drop leaves behind for a shell standing inside the repo,
/// and so what a restore may check the repo back out into.
///
/// Decided without following links: a link to a directory is a path to
/// somewhere else, whatever the directory there holds, and a path that
/// can't be read may hold anything.
fn holds_nothing(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
        && std::fs::read_dir(path).is_ok_and(|mut entries| {
            entries.all(|entry| entry.is_ok_and(|entry| holds_nothing(&entry.path())))
        })
}

/// A `Workspace` is filesystem directory containing git repositories checked out
/// from one or more providers. Each repository's path matches the remote's path,
/// for example:
///     <workspace path>/github.com/fossable/workset
///
/// Workspace root is identified by the presence of a .workset/ directory.
#[derive(Clone, Debug)]
pub struct Workspace {
    /// The workspace directory's filesystem path
    pub path: PathBuf,
}

impl Workspace {
    /// Get the library path for this workspace
    pub fn library_path(&self) -> PathBuf {
        self.path.join(".workset")
    }

    /// Render a repo's path relative to the workspace root as a display string,
    /// falling back to the full path if it isn't under the workspace.
    pub fn relative_name(&self, repo: &Path) -> String {
        repo.strip_prefix(&self.path)
            .unwrap_or(repo)
            .display()
            .to_string()
    }

    /// Locate the workspace containing the current directory: the nearest
    /// directory at or above it holding a `.workset/` library.
    ///
    /// Read-only and infallible, so shell completion can call it on every TAB
    /// press. Finding the library *is* the check that the workspace exists,
    /// so there is nothing left to validate or create once this returns one.
    pub fn discover() -> Option<Self> {
        let mut workspace_root = std::env::current_dir().ok()?;

        // Search up for a .workset/ directory
        loop {
            if workspace_root.join(".workset").is_dir() {
                let workspace = Workspace {
                    path: workspace_root,
                };
                debug!(workspace_path = %workspace.path.display(), "Found workspace");
                return Some(workspace);
            }

            // Try parent directory
            workspace_root = workspace_root.parent()?.to_path_buf();
        }
    }

    /// The path a pattern names inside the workspace, or an error when the
    /// pattern doesn't name anything the workspace contains.
    ///
    /// Patterns are workspace-relative by definition, so an absolute one, or
    /// one with a `..` component, points outside the workspace. Joining those
    /// onto the root anyway escaped it: `workset drop ../repo` matched a repo
    /// the workspace never contained and consumed it, deleting the worktree
    /// and moving the git directory somewhere `restore` could never find it.
    pub fn repo_path(&self, pattern: &RepoPattern) -> Result<PathBuf> {
        let relative = PathBuf::from(pattern.full_path());
        if relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            bail!("'{}' is outside the workspace", pattern.full_path());
        }
        Ok(self.path.join(relative))
    }

    /// Every repo in the working set: the repos the workspace holds, found by
    /// walking it from the root.
    pub fn repos(&self) -> Vec<PathBuf> {
        self.repos_under(&self.path)
    }

    /// The repos of the working set that live under `path`.
    ///
    /// The workspace root is never one of them, even when it holds a `.git`
    /// of its own. A repo, to workset, is something it can drop into the
    /// library and restore later, and the root is neither: dropping it would
    /// mean moving the library inside itself, which is why
    /// [`drop_repo`](Self::drop_repo) refuses it and why
    /// [`resolve_pattern`](Self::resolve_pattern) won't name it. Counting it
    /// as a repo anyway also hid every real one, because the walk stops at
    /// the first `.git` on each branch and the root's sits above them all:
    /// `workset list` in a workspace that was itself a git repo showed that
    /// one nameless row and nothing else, and `workset drop` with no pattern
    /// failed on it without dropping anything.
    ///
    /// A `path` inside a repo's worktree — `repo/src`, say — is that repo's
    /// content, so the repo enclosing it is the one repo under it. Walking
    /// down from there instead found nothing from `repo/src`, so `workset
    /// drop` run in a repo's subdirectory reported that there were no repos
    /// in it, and from `repo/vendor` it found the git directory nested in
    /// `repo`'s worktree and dropped it as though it were a repo of the
    /// working set: the content left `repo` without the `--force` its
    /// uncommitted state called for.
    pub fn repos_under(&self, path: &Path) -> Vec<PathBuf> {
        debug!(path = %path.display(), "Recursively searching for git repositories");
        if self.is_root(path) {
            return worktrees(find_repos_below(path));
        }
        match self.enclosing_repo(path) {
            Some(enclosing) => worktrees(vec![enclosing]),
            None => worktrees(find_repos(path)),
        }
    }

    /// The repository strictly between the workspace root and `path` that
    /// `path` lies inside, if any: the outermost one, since that is where the
    /// walk from the root stops. A symlink on the way ends the search, as it
    /// does the walk, which never follows one.
    fn enclosing_repo(&self, path: &Path) -> Option<(PathBuf, RepoKind)> {
        // Under whichever spelling of the root `path` uses, so the repo
        // comes back spelled the way the rest of the walk spells it
        let (mut ancestor, relative) = match path.strip_prefix(&self.path) {
            Ok(relative) => (self.path.clone(), relative),
            Err(_) => {
                let root = std::fs::canonicalize(&self.path).ok()?;
                let relative = path.strip_prefix(&root).ok()?;
                (root.clone(), relative)
            }
        };

        let mut components = relative.components().peekable();
        while let Some(component) = components.next() {
            // `path` itself is find_repos' to judge
            if components.peek().is_none() {
                break;
            }
            ancestor.push(component);
            if !std::fs::symlink_metadata(&ancestor).is_ok_and(|meta| meta.is_dir()) {
                return None;
            }
            if let Some(kind) = repo_kind(&ancestor) {
                return Some((ancestor, kind));
            }
        }
        None
    }

    /// Whether `path` is this workspace's root directory, compared on
    /// canonical paths so the two spellings of a root reached through a
    /// symlink are still the same directory.
    fn is_root(&self, path: &Path) -> bool {
        let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        canonical(path) == canonical(&self.path)
    }

    /// Search the workspace for local repos matching the given pattern.
    ///
    /// Patterns are always interpreted relative to the workspace root; see
    /// [`resolve_pattern`](Self::resolve_pattern) for turning a pattern the
    /// user typed relative to their current directory into one of these.
    pub fn search(&self, pattern: &RepoPattern) -> Result<Vec<PathBuf>> {
        Ok(self.repos_under(&self.repo_path(pattern)?))
    }

    /// Turn a pattern the user typed relative to `cwd` into one
    /// [`search`](Self::search) can use.
    ///
    /// The CLI documents patterns as relative to the current directory
    /// (`workset drop ./repo`), but [`search`](Self::search) only ever looks
    /// workspace-relative, so `./repo` — and a bare `repo` — matched nothing
    /// whenever the current directory wasn't the workspace root.
    ///
    /// A pattern that names an existing path inside the workspace is that
    /// path, and comes back as a verbatim one
    /// ([`RepoPattern::from_relative_path`]) — the directory is already
    /// located, so there is nothing left to interpret and re-reading it as a
    /// clone URL would only rename it. Anything else is a pattern in the
    /// `[provider]/<path>` sense and is parsed, so a pasted clone URL still
    /// names the repo it was cloned into.
    ///
    /// A pattern spelled as a path — absolute, or starting with `./` or
    /// `../` — is never that fallback, though, whether or not it exists. The
    /// user said where to look, and reading `./repo` from the workspace root
    /// once nothing called `repo` is under the current directory dropped a
    /// different repo than the one at the path typed. It is located from the
    /// current directory as far as the filesystem goes, so a path that names
    /// nothing in the workspace matches nothing, and one that leaves it is
    /// reported as outside the workspace.
    pub fn resolve_pattern(&self, cwd: &Path, pattern: &str) -> RepoPattern {
        let resolved = self.path.canonicalize().ok().and_then(|root| {
            let joined = cwd.join(pattern);
            let target = if spelled_as_path(pattern) {
                locate(&joined)
            } else {
                joined.canonicalize().ok()?
            };
            let relative = target.strip_prefix(root).ok()?;
            // The workspace root itself isn't a pattern for any repo
            (!relative.as_os_str().is_empty()).then(|| relative.display().to_string())
        });

        match resolved {
            Some(relative) => RepoPattern::from_relative_path(&relative),
            // Infallible
            None => pattern.parse().unwrap(),
        }
    }

    /// Drop the repositories matching a pattern from this workspace
    pub fn drop(&self, pattern: &RepoPattern, delete: bool, force: bool) -> Result<DropReport> {
        debug!("Drop requested for pattern: {:?}", pattern);
        self.drop_repos(self.search(pattern)?, delete, force)
    }

    /// Drop every repository of the working set under `path` — the caller's
    /// current directory, for a `workset drop` given no pattern.
    pub fn drop_under(&self, path: &Path, delete: bool, force: bool) -> Result<DropReport> {
        self.drop_repos(self.repos_under(path), delete, force)
    }

    /// Drop each of `repos`, recording what happened to every one of them.
    fn drop_repos(&self, repos: Vec<PathBuf>, delete: bool, force: bool) -> Result<DropReport> {
        let mut report = DropReport::default();
        // Read once, before anything moves: a borrower dropped earlier in
        // this same request goes on borrowing from the same place, now from
        // inside the library
        let loans = self.object_loans();
        for repo in repos {
            self.drop_repo(&repo, delete, force, &loans, &mut report)?;
        }
        Ok(report)
    }

    /// Every repo in the workspace or the library that borrows objects from
    /// another repo's git directory through `objects/info/alternates`.
    ///
    /// The library lives inside the workspace, so the one walk from the root
    /// finds the library's bare entries along with the working set.
    ///
    /// A library entry's relative alternates are read from where its object
    /// directory goes back to on restore, `<workspace>/<path>/.git/objects`,
    /// since that is the only place git ever follows them from. Read from
    /// inside the library they are one directory short (`.workset/<path>/objects`
    /// against `<path>/.git/objects`) and name nothing, so the lender a
    /// relative `git clone --shared` borrows from was dropped from under a
    /// stored borrower, which then failed to restore.
    fn object_loans(&self) -> Vec<ObjectLoan> {
        let library = self.library_path();
        find_repos_below(&self.path)
            .into_iter()
            .filter_map(|(repo, kind)| {
                let objects = objects_dir(&repo, kind);
                let resolve_from = match repo.strip_prefix(&library) {
                    Ok(relative) if kind == RepoKind::Bare => {
                        self.path.join(relative).join(".git").join("objects")
                    }
                    _ => objects.clone(),
                };
                let lenders = borrowed_object_dirs(&objects, &resolve_from);
                if lenders.is_empty() {
                    return None;
                }
                let borrower = std::fs::canonicalize(&objects).unwrap_or(objects);
                Some(ObjectLoan { borrower, lenders })
            })
            .collect()
    }

    /// Drop a single repository: store it in the library (unless deleting) and
    /// remove it from the workspace, recording the outcome in `report`. A repo
    /// with uncommitted or unpushed changes is left alone unless `force`.
    fn drop_repo(
        &self,
        repo: &Path,
        delete: bool,
        force: bool,
        loans: &[ObjectLoan],
        report: &mut DropReport,
    ) -> Result<()> {
        // Everything below moves or deletes the directory, so a path that
        // isn't under the workspace root must never get this far: the library
        // can only hold repos the workspace contains, and workset has no
        // business removing anything else.
        //
        // Containment is decided on canonical paths. A path that merely spells
        // out as workspace-relative proves nothing: `..` walks straight out,
        // and a symlink anywhere along the way points wherever it likes while
        // still reading as a path under the root. Resolving both ends settles
        // where the directory about to be moved or deleted really is.
        let root = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        let relative = std::fs::canonicalize(repo)
            .ok()
            .and_then(|resolved| Some(resolved.strip_prefix(&root).ok()?.to_path_buf()));
        let Some(relative) = relative else {
            bail!("{} is outside the workspace", repo.display());
        };
        // An empty relative path is the workspace root itself, which is not a
        // repo to drop even when it happens to contain a `.git`: the library
        // it would be moved into lives inside it. Saying so beats the
        // "outside the workspace" this used to report about the one directory
        // that is unmistakably in it.
        if relative.as_os_str().is_empty() {
            bail!(
                "{} is the workspace itself, not a repo in it",
                repo.display()
            );
        }
        let relative_path = relative.to_string_lossy().to_string();

        // What a drop does is move a git directory into the library and delete
        // the worktree around it, which only makes sense for a repo that owns
        // its git directory and is the only worktree using it. The two ways
        // `git worktree` breaks that assumption are checked before the status
        // is, and ahead of `force`: neither is outstanding work the user can
        // decide to discard, so there is nothing for `--force` to mean here.
        if let Some(blocker) = worktree_blocker(repo) {
            debug!(repo = %repo.display(), %blocker, "Refusing to drop repository");
            report.skipped.push((relative_path, blocker));
            return Ok(());
        }

        // Other repos reading objects out of this git directory lose them the
        // moment it moves, and for good if it is deleted. That is their work,
        // not this repo's, so it is checked ahead of `force` too.
        match borrowers_of(repo, loans) {
            0 => {}
            count => {
                let blocker = DropBlocker::LentObjects(count);
                debug!(repo = %repo.display(), %blocker, "Refusing to drop repository");
                report.skipped.push((relative_path, blocker));
                return Ok(());
            }
        }

        // Storing has to find room in the library. An entry already at this
        // exact path is one `--force` may replace (checked with the status
        // below). Entries nested under the path, or one the path is nested
        // under, are other repos, and storing here would destroy or bury them
        // whatever `--force` says.
        let library_collision = (!delete)
            .then(|| self.library_collision(&relative))
            .flatten();
        if let Some(blocker) = library_collision
            && blocker != DropBlocker::InLibrary
        {
            debug!(repo = %repo.display(), %blocker, "Refusing to drop repository");
            report.skipped.push((relative_path, blocker));
            return Ok(());
        }

        // Check for uncommitted or unpushed changes unless --force is given.
        // A repo whose status couldn't be read at all is kept as well: this
        // step exists to find work that would be lost, and a repo workset
        // can't see into may be full of it.
        if !force {
            let status = check_repo_status(repo);
            if matches!(
                status,
                RepoStatus::Dirty | RepoStatus::Unpushed | RepoStatus::Unknown
            ) {
                debug!(repo = %repo.display(), ?status, "Refusing to drop repository");
                report
                    .skipped
                    .push((relative_path, DropBlocker::Outstanding(status)));
                return Ok(());
            }

            // A repo no remote was ever fetched from is reported clean, since
            // there is nothing to call its commits "unpushed" against. Storing
            // it in the library keeps them; deleting it destroys the only copy.
            if delete && status == RepoStatus::Clean && !has_published_history(repo) {
                debug!(repo = %repo.display(), "Refusing to delete never-published repository");
                report
                    .skipped
                    .push((relative_path, DropBlocker::Unpublished));
                return Ok(());
            }

            // A submodule's commits live in its git directory under the
            // parent's `.git/modules`, which the status above never looks
            // into. The library keeps that directory; deleting destroys it.
            if delete && modules_hold_unpublished_work(&repo.join(".git").join("modules")) {
                debug!(repo = %repo.display(), "Refusing to delete repository whose submodule holds unpushed commits");
                report
                    .skipped
                    .push((relative_path, DropBlocker::SubmoduleUnpublished));
                return Ok(());
            }

            // Storing replaces whatever the library holds at this path, and
            // that is a different repository's history, not this one's
            // outstanding work: the checks above can't vouch for it.
            if library_collision == Some(DropBlocker::InLibrary) {
                debug!(repo = %repo.display(), "Refusing to overwrite library entry");
                report.skipped.push((relative_path, DropBlocker::InLibrary));
                return Ok(());
            }
        }

        if !delete {
            // Store the repository in the library using workspace-relative path
            self.store_in_library(&relative_path)?;
        }

        // Remove the directory. The caller's working directory is read before
        // anything is deleted, since afterwards it may no longer exist to be
        // read. It is reported resolved, so it is compared with the repo's
        // resolved path.
        debug!(path = ?repo, "Removing directory");
        let cwd = std::env::current_dir().ok();
        let resolved = root.join(&relative);
        let standing_in = cwd
            .as_deref()
            .and_then(|cwd| cwd.strip_prefix(&resolved).ok());
        remove_worktree(repo, standing_in)?;
        prune_empty_dirs(&root, &resolved, cwd.as_deref());
        report.dropped.push(relative_path);
        Ok(())
    }

    /// Clone `url` into `dest`, which must be a path inside this workspace.
    ///
    /// A clone has to make the directories leading to the repo before it knows
    /// whether there is a repo to put in them, so a clone that fails — a
    /// mistyped pattern, a private repo, a remote that is down — has to take
    /// them back out on the way, or a typo leaves a piece of workspace behind
    /// for good.
    ///
    /// So does a clone the user gives up on, which is what raising
    /// `interrupted` says has happened. The repo is made at `dest` before
    /// anything is fetched into it, so a process that simply died on Ctrl-C
    /// left a git directory with no commits behind: `list` showed it as a
    /// repo, a `drop` stored it in the library, and running the same clone
    /// again was refused because the repo was "already in the workspace".
    /// The usual way there is a mistyped name — a forge answers a repo that
    /// doesn't exist by asking who you are, and Ctrl-C is the answer.
    ///
    /// The clone runs on a thread of its own so that this one can still act
    /// when the clone can't: a clone blocked on that prompt, or on a server
    /// that has stopped sending, never looks at the flag. It is given a
    /// moment to stop by itself and is abandoned if it doesn't, and either
    /// way an interrupted clone ends as an error with nothing left at `dest`.
    /// The caller is expected to end the process once this returns.
    pub fn clone_into(&self, url: &str, dest: &Path, interrupted: &Arc<AtomicBool>) -> Result<()> {
        // Only a directory this clone makes is this clone's to take back
        let made_here = dest.symlink_metadata().is_err();

        let (done, outcome) = std::sync::mpsc::channel();
        {
            let (url, dest, interrupted) = (url.to_owned(), dest.to_owned(), interrupted.clone());
            std::thread::spawn(move || {
                // Nobody is listening once the clone has been abandoned
                let _ = done.send(gix_clone(&url, &dest, &interrupted).map(drop));
            });
        }

        let mut stopping_for = Duration::ZERO;
        let result = loop {
            match outcome.recv_timeout(INTERRUPT_POLL) {
                Ok(result) => break result,
                Err(RecvTimeoutError::Disconnected) => break Err(anyhow!("the clone panicked")),
                Err(RecvTimeoutError::Timeout) if !interrupted.load(Ordering::SeqCst) => {}
                Err(RecvTimeoutError::Timeout) if stopping_for < INTERRUPT_GRACE => {
                    stopping_for += INTERRUPT_POLL;
                }
                // Still going, so still waiting on something: abandoned
                Err(RecvTimeoutError::Timeout) => break Ok(()),
            }
        };

        // Whatever the clone made of it: a checkout that was cut short
        // reports success, and so does a clone that was abandoned
        let result = if interrupted.load(Ordering::SeqCst) {
            if made_here {
                let _ = std::fs::remove_dir_all(dest);
            }
            Err(anyhow!("interrupted"))
        } else {
            result
        };

        result.inspect_err(|_| {
            prune_empty_dirs(&self.path, dest, std::env::current_dir().ok().as_deref())
        })
    }

    /// What storing the repo at workspace-relative `relative` in the library
    /// would run into, if anything.
    ///
    /// The library is a tree of git directories, each one ending the walk
    /// that lists it. So a path is free only if no entry sits at or above it
    /// and none sits below it. Checking only for something at the exact path
    /// caused two problems. First, when the library held `host/x/inner`, a
    /// drop of `host/x` was refused as if the library held `host/x` itself,
    /// and the `--force` the message suggested deleted `host/x/inner`'s only
    /// copy to make room. Second, once `host/x` was stored, a drop of
    /// `host/x/inner` moved that repo into `host/x`'s git directory, where no
    /// listing or restore ever found it again.
    fn library_collision(&self, relative: &Path) -> Option<DropBlocker> {
        let library = self.library_path();
        let under_entry = relative
            .ancestors()
            .skip(1)
            .filter(|ancestor| !ancestor.as_os_str().is_empty())
            .any(|ancestor| repo_kind(&library.join(ancestor)).is_some());
        if under_entry {
            return Some(DropBlocker::UnderLibraryEntry);
        }

        let dest = library.join(relative);
        if repo_kind(&dest).is_some() {
            Some(DropBlocker::InLibrary)
        } else if !find_repos(&dest).is_empty() {
            Some(DropBlocker::LibraryHoldsReposBelow)
        } else if std::fs::symlink_metadata(&dest).is_ok() {
            // Not a repo and holding none, but still something storing would
            // remove: treated as the entry `--force` is asked to replace
            Some(DropBlocker::InLibrary)
        } else {
            None
        }
    }

    /// Check if a repository exists in the library
    pub fn library_contains(&self, repo_path: &str) -> bool {
        self.library_path().join(repo_path).exists()
    }

    /// Move the given repository into the library.
    /// relative_path: the relative path of the repo within the workspace (e.g. "github.com/user/repo")
    ///
    /// The git directory moves first and becomes bare second, so that a
    /// store that fails leaves the repo in the workspace exactly as it was.
    /// It used to be the other way around: `core.bare = true` was written
    /// into the repo's own config before anything else, and when the move
    /// then failed — the library on another filesystem (`.workset` is a
    /// symlink to a bigger disk, say), a file sitting where the entry's
    /// parent directory has to go — the drop reported the failure and left
    /// the repo behind bare. Every git command in it then answered "fatal:
    /// this operation must be run in a work tree", `list` called it
    /// unreadable, and nothing said that `git config core.bare false` was the
    /// way out.
    pub fn store_in_library(&self, relative_path: &str) -> Result<()> {
        let source = self.path.join(relative_path).join(".git");
        let dest = self.library_path().join(relative_path);

        // Verify the source .git directory exists
        if std::fs::metadata(&source).is_err() {
            bail!("Repository .git directory not found: {}", source.display());
        }

        debug!(source = %source.display(), dest = %dest.display(), "Storing repository in library");

        // Create parent directories in library if needed
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| anyhow::anyhow!("Failed to create library parent directory: {}", e))?;
        }

        // Clear the library entry if it exists (for re-storing)
        if std::fs::metadata(&dest).is_ok() {
            debug!("Removing existing library entry: {}", dest.display());
            std::fs::remove_dir_all(&dest)
                .map_err(|e| anyhow::anyhow!("Failed to remove existing library entry: {}", e))?;
        }

        // Move the repository to the library, then make it bare. Should
        // either step fail, the directories just made above the entry go
        // again — they exist only to hold it, and nothing else collects them
        // — and the git directory stays, or goes back, where the repo's
        // worktree expects it.
        let cwd = std::env::current_dir().ok();
        if let Err(e) = std::fs::rename(&source, &dest) {
            prune_empty_dirs(&self.path, &dest, cwd.as_deref());
            // A rename never crosses a filesystem, and the OS's own wording
            // for that ("Invalid cross-device link") doesn't say which two
            if e.kind() == std::io::ErrorKind::CrossesDevices {
                bail!(
                    "Failed to move repository to library: {} is on a different filesystem from the workspace",
                    self.library_path().display()
                );
            }
            bail!("Failed to move repository to library: {}", e);
        }
        if let Err(e) = set_bare_in_config(&dest, true) {
            let _ = std::fs::rename(&dest, &source);
            prune_empty_dirs(&self.path, &dest, cwd.as_deref());
            return Err(e);
        }

        Ok(())
    }

    /// Restore a repository from the library to the workspace, the exact
    /// inverse of `store_in_library`: the git directory moves back out of the
    /// library whole, so every local branch, tag, reflog and config key the
    /// repo had when it was dropped comes back with it.
    ///
    /// The worktree around it is checked out from the git directory that just
    /// arrived. It used to be cloned out of the library instead, and the
    /// clone's own git directory thrown away again immediately — which meant
    /// every restore wrote a second copy of the repo's whole object store to
    /// disk and then deleted it, for nothing but the worktree the checkout at
    /// the end of it produced. That copy is the bulk of what a restore costs,
    /// and it grows with the repo's history rather than with its worktree.
    ///
    /// relative_path: the relative path of the repo within the workspace (e.g. "github.com/user/repo")
    pub fn restore_from_library(&self, relative_path: &str) -> Result<()> {
        let source = self.library_path().join(relative_path);
        let dest = self.path.join(relative_path);

        // Verify the library entry exists
        if std::fs::metadata(&source).is_err() {
            bail!(
                "Repository not found in library for path: {}",
                relative_path
            );
        }

        // A restore materializes a worktree where the workspace has none, so a
        // path already holding something is not this repo's to write over —
        // and the rollback below would take whatever is there with it. Only
        // directories holding nothing (and not a link to one) hold nothing to
        // lose: the empty directory a drop from inside the repo keeps for the
        // shell, with the empty directories down to the one it stood in. A
        // git repository there is the repo being checked out already,
        // whatever else it holds; anything else is just in the way, and
        // calling it the repo would send the user looking for one that isn't
        // there.
        if dest.join(".git").exists() {
            bail!("{} is already in the workspace", quote_path(relative_path));
        }
        if std::fs::symlink_metadata(&dest).is_ok() && !holds_nothing(&dest) {
            bail!(
                "something that isn't the repository is already at {}",
                quote_path(&dest.to_string_lossy())
            );
        }

        let git_dir = dest.join(".git");
        std::fs::create_dir_all(&dest).map_err(|e| {
            anyhow::anyhow!("Failed to create {} in the workspace: {}", relative_path, e)
        })?;

        // The git directory moves, rather than being copied: that is what
        // keeps every branch, tag and reflog the repo had, and it is a rename
        // within the workspace, so it costs nothing per object.
        let cwd = std::env::current_dir().ok();
        if let Err(e) = std::fs::rename(&source, &git_dir) {
            prune_empty_dirs(&self.path, &dest, cwd.as_deref());
            bail!("Failed to move repository out of the library: {}", e);
        }

        // Everything from here on writes inside the destination, so a failure
        // puts the git directory back the way the library had it — bare, and
        // under the library path — instead of leaving the repo in a
        // half-restored workspace directory the library no longer holds a copy
        // of.
        if let Err(e) = check_out_worktree(&dest, &git_dir) {
            let _ = set_bare_in_config(&git_dir, true);
            let _ = std::fs::rename(&git_dir, &source);
            // The directory may be the empty one a drop from inside the repo
            // kept, with the caller's shell still standing in it
            let standing_in = cwd
                .as_deref()
                .zip(std::fs::canonicalize(&dest).ok())
                .and_then(|(cwd, dest)| Some(cwd.strip_prefix(dest).ok()?.to_path_buf()));
            let _ = remove_worktree(&dest, standing_in.as_deref());
            prune_empty_dirs(&self.path, &dest, cwd.as_deref());
            return Err(e);
        }
        check_out_submodules(&dest);

        // The entry's directories in the library existed only to hold it, the
        // same way its workspace directories do for a drop: left in place,
        // every restore of `github.com/user/repo` kept `.workset/github.com/user`
        // standing empty, and the library accumulated a tree of every repo it
        // had ever held
        prune_empty_dirs(&self.path, &source, cwd.as_deref());

        Ok(())
    }

    /// List all repositories in the library, by workspace-relative path, in
    /// path order.
    ///
    /// Both shapes of repository count here, unlike in the working set: the
    /// library keeps what it holds as a bare git directory, but an entry that
    /// still has its worktree — a restore that died halfway, a repo moved in
    /// by hand — is an entry all the same, and listing it is what makes it
    /// restorable.
    ///
    /// The walk reports whatever it could reach, the way the workspace walk
    /// in [`repos_under`](Self::repos_under) does: a library that isn't there yet
    /// yields nothing, and a directory inside one that can't be read is
    /// skipped rather than failing the listing. So there is no error to
    /// return, and returning one anyway meant every caller had to invent its
    /// own story for a failure that could not happen — `restore` abandoned
    /// the whole request, `list` silently left the library line out, and the
    /// completions substituted an empty library.
    pub fn list_library(&self) -> Vec<String> {
        let library_path = self.library_path();
        // The library is walked by [`find_repos`], the same walk the working
        // set is enumerated with, so it stops at each entry rather than
        // reading the whole object store inside it, comes out in path order
        // without a sort of its own, and never follows a symlink out of the
        // library. A listing that did follow one named an entry under a
        // library-relative path that wasn't where it was, and `restore` acts
        // on exactly that path: it renamed the link rather than the
        // repository, leaving the workspace wired to a git directory
        // somewhere else and flipping that repository's `core.bare` on the
        // way. A link pointing at one of its own ancestors had no bottom
        // either, and the listing recursed until the stack ran out.
        let repos: Vec<String> = find_repos(&library_path)
            .into_iter()
            .filter_map(|(repo, _)| {
                // The library root itself isn't an entry in the library, so a
                // root that is somehow a repository names no relative path
                let relative = repo.strip_prefix(&library_path).ok()?;
                let relative = relative.to_string_lossy().to_string();
                (!relative.is_empty()).then_some(relative)
            })
            .collect();

        debug!(count = repos.len(), "Found repositories in library");
        repos
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn ordinary_paths_are_printed_as_they_are() {
        for path in [
            "github.com/fossable/workset",
            "repo",
            "",
            // Spaces, dashes and the status glyphs workset prints itself are
            // all ordinary text, and a backslash on its own is a legal
            // character in a name rather than a reason to quote one
            "my repos/a - b",
            "github.com/acme/✓",
            "weird\\name",
            "кирилица/проект",
        ] {
            assert!(
                matches!(quote_path(path), std::borrow::Cow::Borrowed(_)),
                "path should not have been quoted: {:?}",
                path
            );
            assert_eq!(quote_path(path), path);
        }
    }

    #[test]
    fn a_path_cannot_forge_a_line_of_its_own() {
        // The forgery: one repo, named so that its row reads as two
        let forged = "github.com/acme/tool - ⚠ modified\n  github.com/acme/other - ✓ clean";
        let quoted = quote_path(forged);
        assert!(!quoted.contains('\n'), "{}", quoted);
        assert_eq!(
            quoted,
            "\"github.com/acme/tool - ⚠ modified\\n  github.com/acme/other - ✓ clean\""
        );
    }

    #[test]
    fn characters_that_rewrite_the_line_are_escaped() {
        // A carriage return rewrites the line from the start, an ESC
        // sequence erases whatever is already on it, and a bidi override
        // reorders what follows
        assert_eq!(
            quote_path("repo\rsafe - ✓ clean"),
            "\"repo\\rsafe - ✓ clean\""
        );
        assert_eq!(
            quote_path("repo\u{1b}[2K - ✓ clean"),
            "\"repo\\u{1b}[2K - ✓ clean\""
        );
        assert_eq!(
            quote_path("repo\u{202e}txt.evil"),
            "\"repo\\u{202e}txt.evil\""
        );
        assert_eq!(quote_path("a\tb"), "\"a\\tb\"");
        assert_eq!(quote_path("a\u{7f}b"), "\"a\\u{7f}b\"");

        // Quoting a name is also what makes its quotes and backslashes
        // ambiguous, so inside the quotes they're escaped too
        assert_eq!(quote_path("a\"b\\c\nd"), "\"a\\\"b\\\\c\\nd\"");
    }

    /// [`edited_config`] over text, for the cases that are about the config
    /// file rather than about a repository on disk
    fn edit(config: &str, bare: Option<bool>) -> String {
        edited_config(gix::bstr::BStr::new(config), bare)
            .unwrap()
            .to_string()
    }

    /// What git reads `core.worktree` as in the given config text, asked of
    /// git itself so the answer is the one that matters rather than this
    /// test's idea of how config is spelled
    fn git_core_worktree(dir: &Path, config: &str) -> String {
        let path = dir.join("under-test");
        fs::write(&path, config).unwrap();
        git(
            dir,
            &[
                "config",
                "--file",
                &path.to_string_lossy(),
                "--default",
                "",
                "--get",
                "core.worktree",
            ],
        )
    }

    #[test]
    fn set_core_bare_replaces_existing_entry() {
        let config = "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = x\n";
        let updated = edit(config, Some(true));
        assert!(updated.contains("bare = true"));
        assert!(!updated.contains("bare = false"));
        assert!(updated.contains("[remote \"origin\"]"));

        let reverted = edit(&updated, Some(false));
        assert!(reverted.contains("bare = false"));
        assert!(!reverted.contains("bare = true"));
    }

    #[test]
    fn set_core_bare_inserts_under_existing_core_section() {
        let config = "[core]\n\tfilemode = true\n";
        let updated = edit(config, Some(true));
        assert!(updated.contains("[core]\n\tfilemode = true\n\tbare = true"));
    }

    #[test]
    fn set_core_bare_appends_missing_core_section() {
        let config = "[user]\n\tname = example\n";
        let updated = edit(config, Some(false));
        assert!(updated.contains("[core]\n\tbare = false"));
        assert!(updated.contains("name = example"));
    }

    /// A variable may sit on its section header's own line, and `[core]` with
    /// a variable behind it is still the `core` section. Splicing `bare` in
    /// after the text `[core]` appended it to that variable's line instead —
    /// `bare = true worktree = /outside` — which is one bad value git refuses
    /// the whole config over, so the library ended up holding an entry
    /// neither git nor gix would open.
    #[test]
    fn set_core_bare_keeps_a_variable_on_the_header_line_readable() {
        let temp_dir = TempDir::new().unwrap();
        let updated = edit("[core] filemode = true\n", Some(true));

        assert_eq!(
            git_core_worktree(temp_dir.path(), &updated),
            "",
            "{updated:?}"
        );
        let query = ["config", "--file", "under-test", "--get", "core.bare"];
        assert_eq!(git(temp_dir.path(), &query), "true", "{updated:?}");
        let query = ["config", "--file", "under-test", "--get", "core.filemode"];
        assert_eq!(git(temp_dir.path(), &query), "true", "{updated:?}");
    }

    /// `core.worktree` points git at a worktree of its own choosing, which a
    /// repo in the workspace does not get to have, so the key goes whenever
    /// the config is rewritten — whatever case it is spelled in, and wherever
    /// in the `[core]` section it sits. A `worktree` key in some *other*
    /// section is that section's business and stays.
    #[test]
    fn strip_core_worktree_removes_only_the_core_entry() {
        let config = concat!(
            "[core]\n",
            "\trepositoryformatversion = 0\n",
            "\tworktree = /outside\n",
            "\tfilemode = true\n",
            "[CORE]\n",
            "\tWorkTree=/outside/again\n",
            "[core \"sub\"]\n",
            "\tworktree = /kept/subsection\n",
            "[submodule \"x\"]\n",
            "\tworktree = /kept/other-section\n",
        );
        let stripped = edit(config, None);

        assert!(!stripped.contains("/outside"));
        assert!(stripped.contains("\trepositoryformatversion = 0\n"));
        assert!(stripped.contains("\tfilemode = true\n"));
        assert!(stripped.contains("[CORE]\n"));
        assert!(stripped.contains("/kept/subsection"));
        assert!(stripped.contains("/kept/other-section"));
    }

    /// Every spelling git reads the key in, which is not the same thing as
    /// every spelling that looks like a line of config: a variable can share
    /// the section header's line, a header can be followed by a comment and
    /// still open the section for the lines under it, and a value can be
    /// quoted. The first two survived a pass that matched `[core]` as a whole
    /// line, so the key they carried went into the library with the repo and
    /// came back out with it — and then named the worktree of every status
    /// check, `git diff` and later drop of the restored repo.
    #[test]
    fn strip_core_worktree_removes_every_spelling_git_reads() {
        let temp_dir = TempDir::new().unwrap();
        for config in [
            "[core]\n\tworktree = /outside\n",
            "[core] worktree = /outside\n",
            "[core] ; a comment ends the header\n\tworktree = /outside\n",
            "[core] # and so does this one\n\tworktree = /outside\n",
            "[core]\n\tworktree = \"/outside\"\n",
            "[core]\n\tworktree = /out\\\nside\n",
            "[CoRe] WorkTree = /outside\n",
            "[core]\n\tworktree = /first\n\tworktree = /second\n",
            "[core]\n\tbare = false\n[core]\n\tworktree = /outside\n",
        ] {
            // The vector is real: git reads the key out of each of these
            assert_ne!(
                git_core_worktree(temp_dir.path(), config),
                "",
                "git reads no core.worktree in {config:?}"
            );
            let stripped = edit(config, Some(true));
            assert_eq!(
                git_core_worktree(temp_dir.path(), &stripped),
                "",
                "core.worktree survived in {stripped:?}"
            );
        }
    }

    /// A git config value ending in a backslash continues on the next line, so
    /// dropping the entry has to drop the rest of the value with it. Left
    /// behind, the continuation lines read as config of their own — and the
    /// first of them is a path, which git rejects as a bad config line and
    /// which would make the repo unopenable.
    #[test]
    fn strip_core_worktree_takes_a_continued_value_whole() {
        let config = "[core]\n\tworktree = /outside/one\\\n/two\\\n/three\n\tfilemode = true\n";
        let stripped = edit(config, None);

        assert_eq!(stripped, "[core]\n\tfilemode = true\n");
    }

    /// A config with nothing to strip comes back byte for byte, trailing
    /// newline and comments included: the rewrite is only meant to remove the
    /// one key, and the rest of the file is the repo's.
    #[test]
    fn strip_core_worktree_leaves_an_innocent_config_alone() {
        let config = concat!(
            "# a comment of the user's own\n",
            "[core]\n",
            "\tbare = false\n",
            "[remote \"origin\"]\n",
            "\turl = x ; and another\n",
        );
        assert_eq!(edit(config, None), config);
    }

    #[test]
    fn resolve_pattern_is_relative_to_the_current_directory() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().to_path_buf(),
        };
        let parent = temp_dir.path().join("github.com/user");
        fs::create_dir_all(parent.join("project")).unwrap();

        // From the repo's parent, both the documented './repo' form and a bare
        // name resolve to the repo's workspace-relative path
        assert_eq!(
            workspace.resolve_pattern(&parent, "./project").full_path(),
            "github.com/user/project"
        );
        assert_eq!(
            workspace.resolve_pattern(&parent, "project").full_path(),
            "github.com/user/project"
        );

        // A full workspace-relative pattern names nothing under the parent, so
        // it is left alone and still matches from there
        assert_eq!(
            workspace
                .resolve_pattern(&parent, "github.com/user/project")
                .full_path(),
            "github.com/user/project"
        );

        // From the workspace root, a workspace-relative pattern is unchanged
        assert_eq!(
            workspace
                .resolve_pattern(temp_dir.path(), "github.com/user/project")
                .full_path(),
            "github.com/user/project"
        );
    }

    /// `./` and `../` say where to look. Falling back to reading such a
    /// pattern from the workspace root once nothing is at it under the current
    /// directory turned `workset drop ./local/repo`, run from
    /// `github.com/user`, into a drop of the root's `local/repo`.
    #[test]
    fn a_pattern_spelled_as_a_path_is_never_read_from_the_root() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let root = workspace.path.clone();
        let cwd = root.join("github.com/user");
        fs::create_dir_all(&cwd).unwrap();
        repo_with_a_commit(&root.join("local/repo"));

        // Nothing is at ./local/repo under the current directory, so it
        // matches nothing — rather than the repo at the root's local/repo
        let pattern = workspace.resolve_pattern(&cwd, "./local/repo");
        assert_eq!(pattern.full_path(), "github.com/user/local/repo");
        let report = workspace.drop(&pattern, true, true).unwrap();
        assert!(report.is_empty());
        assert!(root.join("local/repo/.git").exists());

        // A missing path that stays inside the workspace isn't "outside" it,
        // whether it climbs with '..' or is spelled absolute
        let pattern = workspace.resolve_pattern(&cwd, "../../local/missing");
        assert_eq!(pattern.full_path(), "local/missing");
        assert!(workspace.search(&pattern).unwrap().is_empty());
        let absolute = root.join("local/missing");
        let pattern = workspace.resolve_pattern(&cwd, absolute.to_str().unwrap());
        assert_eq!(pattern.full_path(), "local/missing");

        // A path spelled as one isn't read as a clone URL either
        let pattern = workspace.resolve_pattern(&root, "./github.com/user/repo.git");
        assert_eq!(pattern.full_path(), "github.com/user/repo.git");

        // Climbing out of a directory that doesn't exist is refused rather
        // than folded into a path that might
        let pattern = workspace.resolve_pattern(&cwd, "./missing/../../../local/repo");
        assert!(workspace.search(&pattern).is_err());
        assert!(root.join("local/repo/.git").exists());

        // And leaving the workspace is still reported as such
        let pattern = workspace.resolve_pattern(&cwd, "../../../elsewhere");
        let error = workspace.search(&pattern).unwrap_err().to_string();
        assert!(error.contains("outside the workspace"), "{error}");

        // The repo is still reachable by every spelling that does name it
        for spelling in ["../../local/repo", "local/repo"] {
            assert_eq!(
                workspace.resolve_pattern(&cwd, spelling).full_path(),
                "local/repo",
                "resolving {spelling}"
            );
        }
    }

    /// A directory name is not a URL, however much it looks like one. Parsing
    /// one as a clone URL renames it — `.git` comes off the end, the userinfo
    /// before an '@' goes, and the ':' of `host:owner` turns into a '/' — and
    /// `drop` then moves or deletes whatever the rewritten name happens to
    /// land on instead of the repo the user named.
    #[test]
    fn a_pattern_that_names_a_directory_is_not_read_as_a_url() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().to_path_buf(),
        };
        let root = temp_dir.path();

        for name in [
            "github.com/user/repo.git",
            "evil@github.com/thing",
            "host:owner",
        ] {
            fs::create_dir_all(root.join(name)).unwrap();
            assert_eq!(
                workspace.resolve_pattern(root, name).full_path(),
                name,
                "resolving {name}"
            );
        }

        // What the parse would have turned each of them into: real
        // directories, so resolving them still has to reach them and not the
        // URL-shaped neighbours above
        for name in ["github.com/user/repo", "github.com/thing", "host/owner"] {
            fs::create_dir_all(root.join(name)).unwrap();
            assert_eq!(
                workspace.resolve_pattern(root, name).full_path(),
                name,
                "resolving {name}"
            );
        }
    }

    /// A clone URL is still a pattern: `clone` takes the one a forge hands
    /// out, so the repo it put in the workspace has to be reachable by the
    /// same spelling afterwards.
    #[test]
    fn a_pattern_that_names_nothing_on_disk_is_still_read_as_a_url() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().to_path_buf(),
        };
        let root = temp_dir.path();

        for url in [
            "https://github.com/jqlang/jq.git",
            "git@github.com:jqlang/jq.git",
            "github.com/jqlang/jq.git",
        ] {
            assert_eq!(
                workspace.resolve_pattern(root, url).full_path(),
                "github.com/jqlang/jq",
                "resolving {url}"
            );
        }
    }

    #[test]
    fn resolve_pattern_keeps_patterns_it_cannot_place_in_the_workspace() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        let root = temp_dir.path().join("ws");
        fs::create_dir_all(root.join("repo")).unwrap();
        fs::create_dir_all(temp_dir.path().join("outside")).unwrap();

        // Nonexistent paths can't be resolved, so the pattern passes through
        assert_eq!(
            workspace.resolve_pattern(&root, "missing").full_path(),
            "missing"
        );

        // Neither are paths that escape the workspace
        assert_eq!(
            workspace.resolve_pattern(&root, "../outside").full_path(),
            "../outside"
        );

        // Nor the workspace root itself, which names no repo
        assert_eq!(workspace.resolve_pattern(&root, ".").full_path(), ".");
    }

    #[test]
    fn search_refuses_patterns_that_point_outside_the_workspace() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(temp_dir.path().join("ws/github.com/user/project/.git")).unwrap();
        let outside = temp_dir.path().join("outside/repo");
        fs::create_dir_all(outside.join(".git")).unwrap();

        // A pattern naming a repo the workspace contains still resolves
        let inside = "github.com/user/project".parse::<RepoPattern>().unwrap();
        assert_eq!(workspace.search(&inside).unwrap().len(), 1);

        // Everything that leaves the workspace is refused, however it gets out
        let escaping = [
            "../outside/repo".to_string(),
            "github.com/../../outside/repo".to_string(),
            outside.to_string_lossy().to_string(),
        ];
        for pattern in escaping {
            let error = workspace
                .search(&pattern.parse::<RepoPattern>().unwrap())
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("outside the workspace"),
                "pattern {pattern}: {error}"
            );
        }
    }

    #[test]
    fn drop_leaves_repos_outside_the_workspace_alone() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let outside = temp_dir.path().join("outside/repo");
        fs::create_dir_all(&outside).unwrap();
        gix::init(&outside).unwrap();
        fs::write(outside.join("file.txt"), "important").unwrap();

        let pattern = "../outside/repo".parse::<RepoPattern>().unwrap();
        // Deleting and storing in the library are both destructive, and the
        // repo belongs to neither the workspace nor its library
        for delete in [false, true] {
            assert!(workspace.drop(&pattern, delete, true).is_err());
            assert!(outside.join("file.txt").exists());
            assert!(outside.join(".git").exists());
        }

        // Nor was the repo smuggled into the workspace on the way out
        assert!(workspace.repos().is_empty());
    }

    /// `workset init` in a directory that is already a git repo — a checkout
    /// of someone's `~/src`, a dotfiles repo, anything — used to leave the
    /// tool blind: the walk stops at the first `.git` it finds on each branch,
    /// and the root's sits above every repo in the workspace, so the working
    /// set came back as the root alone and not one of the repos actually in
    /// it.
    #[test]
    fn a_workspace_that_is_itself_a_repo_reports_the_repos_in_it() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let workspace = Workspace {
            path: root.to_path_buf(),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        gix::init(root).unwrap();

        let one = root.join("github.com/user/one");
        repo_with_a_commit(&one);
        let two = root.join("github.com/user/two");
        repo_with_a_commit(&two);

        // The repos in the workspace, and only those: the root is a directory
        // workset keeps repos in, not one of the repos it keeps
        assert_eq!(workspace.repos(), vec![one.clone(), two.clone()]);

        // The same walk backs every pattern that names the root, so
        // `workset drop` with no pattern and `workset drop .` see them too
        for pattern in ["", ".", "./"] {
            assert_eq!(
                workspace
                    .search(&pattern.parse::<RepoPattern>().unwrap())
                    .unwrap(),
                vec![one.clone(), two.clone()],
                "pattern {pattern:?}"
            );
        }
        assert_eq!(workspace.repos_under(root), vec![one.clone(), two.clone()]);

        // A repo below the root still ends the walk there, so a git directory
        // inside one of them is that repo's content and not a row of its own
        fs::create_dir_all(one.join("vendor/dep/.git")).unwrap();
        assert_eq!(workspace.repos(), vec![one.clone(), two]);
        assert_eq!(workspace.repos_under(&one), vec![one]);
    }

    /// Below a repo's root is still that repo. `workset drop` from
    /// `app/src` used to report no repos at all, and from `app/vendor` it
    /// dropped the git directory nested in app's worktree — app's content,
    /// not a repo of the working set — without the `--force` app's
    /// uncommitted state calls for.
    #[test]
    fn a_path_inside_a_repo_is_that_repo() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let app = workspace.path.join("h.com/u/app");
        repo_with_a_commit(&app);
        fs::create_dir_all(app.join("src")).unwrap();
        let nested = app.join("vendor/lib");
        repo_with_a_commit(&nested);
        assert_eq!(workspace.repos(), vec![app.clone()]);

        for below in ["src", "vendor", "vendor/lib", "vendor/lib/missing"] {
            assert_eq!(
                workspace.repos_under(&app.join(below)),
                vec![app.clone()],
                "under {below}"
            );
            let pattern = format!("h.com/u/app/{below}")
                .parse::<RepoPattern>()
                .unwrap();
            assert_eq!(
                workspace.search(&pattern).unwrap(),
                vec![app.clone()],
                "pattern {below}"
            );
        }

        // The nested repo is untracked content of app, so app is dirty and
        // the drop keeps both where they are
        let report = workspace
            .drop_under(&app.join("vendor"), false, false)
            .unwrap();
        assert!(report.dropped.is_empty());
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].0, "h.com/u/app");
        assert!(nested.join(".git").exists());

        // Nor is anything inside a library entry a repo of the working set
        let stored = workspace.library_path().join("h.com/u/stored");
        fs::create_dir_all(stored.join("objects")).unwrap();
        fs::create_dir_all(stored.join("refs")).unwrap();
        fs::write(stored.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(workspace.repos_under(&stored.join("refs")).is_empty());
    }

    /// Dropping "everything here" from the root of a workspace that is itself
    /// a repo takes the repos in it and leaves the workspace standing. It used
    /// to fail on the root with "outside the workspace" — the one directory
    /// that is unmistakably inside it — and drop nothing at all.
    #[test]
    fn dropping_everything_leaves_a_workspace_that_is_itself_a_repo_standing() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let workspace = Workspace {
            path: root.to_path_buf(),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        repo_with_a_commit(root);
        fs::write(root.join("notes.txt"), "the root's own content").unwrap();

        let repo = root.join("github.com/user/one");
        repo_with_a_commit(&repo);

        let report = workspace
            .drop(&".".parse::<RepoPattern>().unwrap(), false, false)
            .unwrap();
        assert_eq!(report.dropped, vec!["github.com/user/one".to_string()]);
        assert!(report.skipped.is_empty());
        assert!(!repo.exists());
        assert_eq!(workspace.list_library(), ["github.com/user/one"]);

        // The workspace itself came through untouched: its git directory, the
        // library the drop just wrote to, and the files it was tracking
        assert!(root.join(".git").is_dir());
        assert!(workspace.library_path().is_dir());
        assert!(root.join("notes.txt").exists());

        // And it can't be dropped by naming it either, however it is spelled
        for pattern in ["", ".", "./"] {
            let report = workspace
                .drop(&pattern.parse::<RepoPattern>().unwrap(), true, true)
                .unwrap();
            assert!(report.is_empty(), "pattern {pattern:?}: {report:?}");
            assert!(root.join(".git").is_dir(), "pattern {pattern:?}");
            assert!(root.join("notes.txt").exists(), "pattern {pattern:?}");
        }
    }

    #[test]
    fn commit_less_repo_holding_work_is_dirty_not_empty() {
        let temp_dir = TempDir::new().unwrap();
        let repo_path = temp_dir.path();
        gix::init(repo_path).unwrap();

        // Freshly initialized and genuinely empty
        assert_eq!(
            check_repo_status(repo_path),
            RepoStatus::NoCommits,
            "an empty repo has no work to lose"
        );

        // A file in the worktree is work that exists nowhere else yet, which
        // the commit-less case used to hide behind NoCommits
        fs::write(repo_path.join("notes.txt"), "unfinished").unwrap();
        assert_eq!(check_repo_status(repo_path), RepoStatus::Dirty);
    }

    #[test]
    fn drop_refuses_a_commit_less_repo_holding_uncommitted_work() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("fresh");
        fs::create_dir_all(&repo).unwrap();
        gix::init(&repo).unwrap();
        fs::write(repo.join("notes.txt"), "unfinished").unwrap();

        let pattern = "fresh".parse::<RepoPattern>().unwrap();
        let report = workspace.drop(&pattern, false, false).unwrap();

        // Nothing but the worktree holds this file, so the drop leaves it be
        assert!(report.dropped.is_empty());
        assert_eq!(
            report.skipped,
            vec![(
                "fresh".to_string(),
                DropBlocker::Outstanding(RepoStatus::Dirty)
            )]
        );
        assert_eq!(
            fs::read_to_string(repo.join("notes.txt")).unwrap(),
            "unfinished"
        );

        // An empty one has nothing to lose and still drops
        let empty = workspace.path.join("empty");
        fs::create_dir_all(&empty).unwrap();
        gix::init(&empty).unwrap();
        let report = workspace
            .drop(&"empty".parse::<RepoPattern>().unwrap(), false, false)
            .unwrap();
        assert_eq!(report.dropped, vec!["empty".to_string()]);
        assert!(!empty.exists());
    }

    /// Lay out a linked worktree the way `git worktree add` does: the worktree
    /// keeps a `.git` *file* naming a registration directory under the main
    /// repo's git directory, and that registration's `gitdir` file names the
    /// file pointing at it.
    fn add_linked_worktree(main_repo: &Path, worktree: &Path, name: &str) {
        let registration = main_repo.join(".git").join("worktrees").join(name);
        fs::create_dir_all(&registration).unwrap();
        fs::create_dir_all(worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", registration.display()),
        )
        .unwrap();
        fs::write(
            registration.join("gitdir"),
            format!("{}\n", worktree.join(".git").display()),
        )
        .unwrap();
    }

    /// A linked worktree has no git directory of its own — the one it uses
    /// belongs to the repo it was added from. There is nothing here the
    /// library can hold, and taking the directory anyway leaves that repo
    /// registering a worktree that no longer exists.
    #[test]
    fn drop_refuses_a_linked_worktree() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();

        let main_repo = workspace.path.join("main");
        fs::create_dir_all(&main_repo).unwrap();
        gix::init(&main_repo).unwrap();
        let worktree = workspace.path.join("feature");
        add_linked_worktree(&main_repo, &worktree, "feature");
        fs::write(worktree.join("work.txt"), "only here").unwrap();

        let pattern = "feature".parse::<RepoPattern>().unwrap();
        // Nothing the user can decide to discard, so neither flag gets past it
        for (delete, force) in [(false, false), (false, true), (true, true)] {
            let report = workspace.drop(&pattern, delete, force).unwrap();
            assert!(report.dropped.is_empty());
            assert_eq!(
                report.skipped,
                vec![("feature".to_string(), DropBlocker::BorrowedGitDir)]
            );
            assert_eq!(
                fs::read_to_string(worktree.join("work.txt")).unwrap(),
                "only here"
            );
            assert!(worktree.join(".git").is_file());
        }
    }

    /// A repo whose `.git` is a symlink is an ordinary repository to git, and
    /// the git directory it names is not the repo's to give away: dropping it
    /// wrote `core.bare = true` into a directory that may sit anywhere on the
    /// machine — breaking every working tree that reads through it — moved the
    /// link rather than the git directory into the library, and then deleted
    /// the worktree, leaving nothing behind that a restore could rebuild.
    #[cfg(unix)]
    #[test]
    fn drop_refuses_a_symlinked_git_dir() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();

        // The git directory lives outside the workspace, as it does for a
        // checkout that keeps its history on another disk — or for one that
        // arrived as files with the link already in it
        let git_dir = temp_dir.path().join("elsewhere/tool.git");
        fs::create_dir_all(&git_dir).unwrap();
        gix::init_bare(&git_dir).unwrap();
        let config = git_dir.join("config");
        let config_before = fs::read_to_string(&config).unwrap();

        let repo = workspace.path.join("tool");
        fs::create_dir_all(&repo).unwrap();
        std::os::unix::fs::symlink(&git_dir, repo.join(".git")).unwrap();
        fs::write(repo.join("notes.txt"), "only here").unwrap();

        let pattern = "tool".parse::<RepoPattern>().unwrap();
        // The link is not outstanding work the user can decide to discard, so
        // `--force` doesn't get past it either
        for (delete, force) in [(false, false), (false, true), (true, true)] {
            let report = workspace.drop(&pattern, delete, force).unwrap();
            assert!(report.dropped.is_empty());
            assert_eq!(
                report.skipped,
                vec![("tool".to_string(), DropBlocker::LinkedGitDir)]
            );
            // The worktree, and the git directory the link points at, are
            // exactly as they were
            assert_eq!(
                fs::read_to_string(repo.join("notes.txt")).unwrap(),
                "only here"
            );
            assert!(
                fs::symlink_metadata(repo.join(".git"))
                    .unwrap()
                    .is_symlink()
            );
            assert_eq!(fs::read_to_string(&config).unwrap(), config_before);
            assert!(!workspace.library_contains("tool"));
        }
    }

    /// `.git` is part of whatever a repo was when it arrived, so `.git/config`
    /// need not be a file of the repo's own. Written in place, the `core.bare`
    /// flip a drop makes went straight through a symlink — and through the
    /// bytes a hard link shares — and rewrote a file anywhere the user can
    /// write: `[core] bare = true` appended on the way into the library, and
    /// `bare = false` on the way back out. Aimed at the user's `~/.gitconfig`
    /// that sets `core.bare` globally, which leaves every non-bare repository
    /// on the machine refusing to work.
    ///
    /// `drop_repo`'s containment check can't catch this one: the path it
    /// resolves is the link's, and the link is inside the workspace.
    #[cfg(unix)]
    #[test]
    fn a_drop_does_not_write_through_a_linked_config() {
        for hard in [false, true] {
            let temp_dir = TempDir::new().unwrap();
            let workspace = Workspace {
                path: temp_dir.path().join("ws"),
            };
            fs::create_dir_all(workspace.library_path()).unwrap();
            let repo = workspace.path.join("tool");
            repo_with_a_commit(&repo);

            // A file of the user's own, which is what `.git/config` names
            let victim = temp_dir.path().join("gitconfig");
            fs::write(&victim, "[core]\n\tpager = less\n").unwrap();
            let victim_before = fs::read_to_string(&victim).unwrap();

            let config = repo.join(".git/config");
            fs::remove_file(&config).unwrap();
            if hard {
                fs::hard_link(&victim, &config).unwrap();
            } else {
                std::os::unix::fs::symlink(&victim, &config).unwrap();
            }

            let pattern = "tool".parse::<RepoPattern>().unwrap();
            let report = workspace.drop(&pattern, false, false).unwrap();
            assert_eq!(report.dropped, vec!["tool".to_string()], "hard: {hard}");
            assert_eq!(
                fs::read_to_string(&victim).unwrap(),
                victim_before,
                "the drop wrote through the link (hard: {hard})"
            );

            // The repo still reads the config it was reading, as a file of its
            // own: the entry the library holds is bare, and nothing but this
            // git directory was written to say so
            let entry = workspace.library_path().join("tool");
            let stored = entry.join("config");
            assert!(fs::symlink_metadata(&stored).unwrap().file_type().is_file());
            assert!(
                fs::read_to_string(&stored)
                    .unwrap()
                    .contains("pager = less")
            );
            assert_eq!(git(&entry, &["config", "core.bare"]), "true");

            // And the way back out leaves it alone just the same
            workspace.restore_from_library("tool").unwrap();
            assert_eq!(
                fs::read_to_string(&victim).unwrap(),
                victim_before,
                "the restore wrote through the link (hard: {hard})"
            );
            assert_eq!(git(&repo, &["config", "core.bare"]), "false");
            assert_eq!(check_repo_status(&repo), RepoStatus::Clean);
        }
    }

    /// The git directory under a main worktree is the one every linked
    /// worktree reads through. Moving it into the library breaks each of them
    /// where it stands, and because nothing can be read out of them afterwards
    /// they report as having no commits — the status that tells a later drop
    /// they are empty and safe to consume.
    #[test]
    fn drop_refuses_the_main_worktree_of_a_live_linked_worktree() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();

        let main_repo = workspace.path.join("main");
        fs::create_dir_all(&main_repo).unwrap();
        gix::init(&main_repo).unwrap();
        // One inside the workspace and one outside it: either way the drop is
        // what breaks them, so where they sit doesn't decide anything
        add_linked_worktree(&main_repo, &workspace.path.join("feature"), "feature");
        add_linked_worktree(&main_repo, &temp_dir.path().join("elsewhere"), "elsewhere");

        let pattern = "main".parse::<RepoPattern>().unwrap();
        for (delete, force) in [(false, false), (false, true), (true, true)] {
            let report = workspace.drop(&pattern, delete, force).unwrap();
            assert!(report.dropped.is_empty());
            assert_eq!(
                report.skipped,
                vec![("main".to_string(), DropBlocker::MainWorktree(2))]
            );
            assert!(main_repo.join(".git").is_dir());
        }

        // Taking the worktrees away leaves a repo nothing else is using
        fs::remove_dir_all(workspace.path.join("feature")).unwrap();
        fs::remove_dir_all(temp_dir.path().join("elsewhere")).unwrap();
        let report = workspace.drop(&pattern, false, false).unwrap();
        assert_eq!(report.dropped, vec!["main".to_string()]);
    }

    /// `git clone --shared` (and `--reference`) leaves a repo that reads its
    /// objects out of another one's git directory and holds no copy of them.
    /// Moving that git directory into the library left the borrower reading
    /// "bad object HEAD", and deleting it destroyed the borrower's history,
    /// with the lender reported dropped either way. A borrower in the library
    /// borrows just the same, and so does one borrowing through another.
    #[test]
    fn drop_refuses_a_repo_others_borrow_objects_from() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let lender = workspace.path.join("lender");
        repo_with_a_commit(&lender);
        git(
            &workspace.path,
            &["clone", "--quiet", "--shared", "lender", "borrower"],
        );
        git(
            &workspace.path,
            &["clone", "--quiet", "--shared", "borrower", "chained"],
        );
        let blocked = |name: &str, count: usize| {
            let pattern = name.parse::<RepoPattern>().unwrap();
            for (delete, force) in [(false, false), (false, true), (true, true)] {
                let report = workspace.drop(&pattern, delete, force).unwrap();
                assert!(report.dropped.is_empty());
                assert_eq!(
                    report.skipped,
                    vec![(name.to_string(), DropBlocker::LentObjects(count))]
                );
                assert!(workspace.path.join(name).join(".git").is_dir());
            }
        };
        // `chained` borrows from `lender` through `borrower`
        blocked("lender", 2);
        blocked("borrower", 1);

        // Once `chained` holds its own objects, `borrower` lends to nobody
        let chained = workspace.path.join("chained");
        git(&chained, &["repack", "--quiet", "-a", "-d"]);
        fs::remove_file(chained.join(".git/objects/info/alternates")).unwrap();
        let report = workspace
            .drop(&"borrower".parse::<RepoPattern>().unwrap(), false, false)
            .unwrap();
        assert_eq!(report.dropped, vec!["borrower".to_string()]);

        // From the library, it still borrows from `lender`
        blocked("lender", 1);
        let stored = workspace.library_path().join("borrower");
        git(&stored, &["repack", "--quiet", "-a", "-d"]);
        fs::remove_file(stored.join("objects/info/alternates")).unwrap();
        let report = workspace
            .drop(&"lender".parse::<RepoPattern>().unwrap(), true, true)
            .unwrap();
        assert_eq!(report.dropped, vec!["lender".to_string()]);

        // And what was borrowed survived the lender's going
        workspace.restore_from_library("borrower").unwrap();
        assert_eq!(
            check_repo_status(&workspace.path.join("borrower")),
            RepoStatus::Clean
        );
        assert_eq!(check_repo_status(&chained), RepoStatus::Clean);
    }

    /// A relative alternates entry is relative to the borrower's object
    /// directory, and git only ever follows it from the workspace: in the
    /// library the entry sits one directory shallower and names nothing. The
    /// lender was dropped from under a stored borrower like that, which then
    /// failed to restore ("Could not peel reference to an object").
    #[test]
    fn drop_refuses_a_repo_a_stored_borrower_names_relatively() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let lender = workspace.path.join("host/lender");
        repo_with_a_commit(&lender);
        let borrower = workspace.path.join("host/borrower");
        git(
            &workspace.path,
            &[
                "clone",
                "--quiet",
                "--shared",
                "host/lender",
                "host/borrower",
            ],
        );
        // What `git clone --shared` writes, made relative
        fs::write(
            borrower.join(".git/objects/info/alternates"),
            "../../../lender/.git/objects\n",
        )
        .unwrap();
        assert_eq!(check_repo_status(&borrower), RepoStatus::Clean);

        let report = workspace
            .drop(
                &"host/borrower".parse::<RepoPattern>().unwrap(),
                false,
                false,
            )
            .unwrap();
        assert_eq!(report.dropped, vec!["host/borrower".to_string()]);

        let pattern = "host/lender".parse::<RepoPattern>().unwrap();
        for (delete, force) in [(false, false), (false, true), (true, true)] {
            let report = workspace.drop(&pattern, delete, force).unwrap();
            assert!(report.dropped.is_empty());
            assert_eq!(
                report.skipped,
                vec![("host/lender".to_string(), DropBlocker::LentObjects(1))]
            );
            assert!(lender.join(".git").is_dir());
        }

        workspace.restore_from_library("host/borrower").unwrap();
        assert_eq!(check_repo_status(&borrower), RepoStatus::Clean);
    }

    /// `git clone --shared` pointed at a submodule's checkout borrows from the
    /// submodule's git directory under the parent's `.git/modules`, which a
    /// drop of the parent takes with it just the same. The drop went ahead
    /// and left the borrower reading "bad object HEAD".
    #[test]
    fn drop_refuses_a_repo_whose_submodule_others_borrow_objects_from() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let upstream = temp_dir.path().join("upstream");
        repo_with_a_commit(&upstream);

        let parent = workspace.path.join("parent");
        repo_with_a_commit(&parent);
        git(
            &parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                &upstream.to_string_lossy(),
                "vendor/sub",
            ],
        );
        git(&parent, &["commit", "--quiet", "-m", "add submodule"]);
        git(
            &workspace.path,
            &[
                "clone",
                "--quiet",
                "--shared",
                "parent/vendor/sub",
                "borrower",
            ],
        );

        let pattern = "parent".parse::<RepoPattern>().unwrap();
        for (delete, force) in [(false, false), (false, true), (true, true)] {
            let report = workspace.drop(&pattern, delete, force).unwrap();
            assert!(report.dropped.is_empty());
            assert_eq!(
                report.skipped,
                vec![("parent".to_string(), DropBlocker::LentObjects(1))]
            );
            assert!(parent.join(".git/modules/vendor/sub").is_dir());
        }
        assert_eq!(
            check_repo_status(&workspace.path.join("borrower")),
            RepoStatus::Clean
        );
    }

    /// `git worktree` leaves the registration behind when the worktree itself
    /// is deleted rather than removed; `git worktree prune` is what collects
    /// it. Nothing points at the git directory through a registration like
    /// that, so it is no reason to keep a repo in the workspace.
    #[test]
    fn a_pruned_linked_worktree_does_not_block_a_drop() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();

        let main_repo = workspace.path.join("main");
        fs::create_dir_all(&main_repo).unwrap();
        gix::init(&main_repo).unwrap();
        let worktree = temp_dir.path().join("gone");
        add_linked_worktree(&main_repo, &worktree, "gone");
        fs::remove_dir_all(&worktree).unwrap();

        let report = workspace
            .drop(&"main".parse::<RepoPattern>().unwrap(), false, false)
            .unwrap();
        assert_eq!(report.dropped, vec!["main".to_string()]);
        assert!(workspace.library_contains("main"));
    }

    #[test]
    fn drop_repo_refuses_a_path_outside_the_workspace() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let outside = temp_dir.path().join("outside/repo");
        fs::create_dir_all(&outside).unwrap();
        gix::init(&outside).unwrap();

        // The last gate before a directory is moved or deleted holds on its
        // own, for a path that never went through a pattern
        let mut report = DropReport::default();
        let through_the_root = workspace.path.join("../outside/repo");
        for repo in [outside.clone(), through_the_root] {
            assert!(
                workspace
                    .drop_repo(&repo, true, true, &[], &mut report)
                    .is_err()
            );
        }
        assert!(outside.join(".git").exists());
        assert!(report.is_empty());
    }

    /// A repo's path is its remote's path, so the directories above it are
    /// workset's bookkeeping rather than anything the user put there. Leaving
    /// them behind empty meant a workspace emptied of every repo still held a
    /// directory tree naming each one.
    #[test]
    fn drop_takes_the_directories_it_leaves_empty_with_it() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let root = workspace.path.clone();
        repo_with_a_commit(&root.join("github.com/user/project"));

        let report = workspace
            .drop(
                &"github.com/user/project".parse::<RepoPattern>().unwrap(),
                false,
                false,
            )
            .unwrap();
        assert_eq!(report.dropped, vec!["github.com/user/project".to_string()]);

        // Nothing is left of the repo's path, but the workspace itself and the
        // library holding the repo are untouched
        assert!(!root.join("github.com").exists());
        assert!(root.is_dir());
        assert!(workspace.library_contains("github.com/user/project"));

        // And a restore builds the path back, so the pruning costs nothing
        workspace
            .restore_from_library("github.com/user/project")
            .unwrap();
        assert!(root.join("github.com/user/project/.git").is_dir());
    }

    /// Only the directories that the dropped repo was the last thing in are
    /// workset's to remove: anything still holding something stays, whether
    /// that something is another repo or a file the user left there.
    #[test]
    fn drop_keeps_a_directory_that_still_holds_something() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let root = workspace.path.clone();
        repo_with_a_commit(&root.join("github.com/user/first"));
        repo_with_a_commit(&root.join("github.com/user/second"));
        repo_with_a_commit(&root.join("gitlab.com/group/only"));
        fs::write(root.join("gitlab.com/notes.txt"), "mine").unwrap();

        let report = workspace
            .drop(
                &"github.com/user/first".parse::<RepoPattern>().unwrap(),
                false,
                false,
            )
            .unwrap();
        assert_eq!(report.dropped, vec!["github.com/user/first".to_string()]);

        // The sibling repo is still in the workspace, so its parents are too
        assert!(!root.join("github.com/user/first").exists());
        assert!(root.join("github.com/user/second/.git").is_dir());

        let report = workspace
            .drop(
                &"gitlab.com/group/only".parse::<RepoPattern>().unwrap(),
                false,
                false,
            )
            .unwrap();
        assert_eq!(report.dropped, vec!["gitlab.com/group/only".to_string()]);

        // The empty group directory goes; the one with the user's file in it
        // is not workset's to clean up
        assert!(!root.join("gitlab.com/group").exists());
        assert_eq!(
            fs::read_to_string(root.join("gitlab.com/notes.txt")).unwrap(),
            "mine"
        );
    }

    /// A restore has to put the worktree back as well as the git directory:
    /// the library keeps the repo bare, so the files it tracks exist nowhere
    /// until the restore writes them out. The index it writes has to describe
    /// exactly what it wrote, too, or every later status check reads the whole
    /// worktree as uncommitted work and `drop` refuses to take the repo back.
    #[test]
    fn restore_writes_the_worktree_and_an_index_that_matches_it() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("github.com/user/project");
        repo_with_a_commit(&repo);
        fs::create_dir_all(repo.join("src/nested")).unwrap();
        fs::write(repo.join("src/nested/one.txt"), "tracked\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "--quiet", "-m", "two"]);

        // A commit only a second branch can reach, so the restore is held to
        // bringing the whole git directory back rather than just HEAD's branch
        git(&repo, &["checkout", "--quiet", "-b", "side"]);
        git(
            &repo,
            &["commit", "--quiet", "--allow-empty", "-m", "on side"],
        );
        let side = git(&repo, &["rev-parse", "side"]);
        git(&repo, &["checkout", "--quiet", "main"]);

        let pattern = "github.com/user/project".parse::<RepoPattern>().unwrap();
        let report = workspace.drop(&pattern, false, false).unwrap();
        assert_eq!(report.dropped, vec!["github.com/user/project".to_string()]);
        assert!(!repo.exists());

        workspace
            .restore_from_library("github.com/user/project")
            .unwrap();

        assert_eq!(
            fs::read_to_string(repo.join("src/nested/one.txt")).unwrap(),
            "tracked\n"
        );
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);
        assert_eq!(git(&repo, &["rev-parse", "side"]), side);
        assert_eq!(git(&repo, &["config", "core.bare"]), "false");
        // The library hands the repo over rather than keeping a stale copy
        assert!(!workspace.library_contains("github.com/user/project"));
    }

    /// The directories above a library entry exist only to hold it, so a
    /// restore takes the ones it empties with it — and stops at the first one
    /// still holding another entry, and at the library itself.
    #[test]
    fn restore_removes_the_library_directories_it_empties() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let one = workspace.path.join("github.com/user/one");
        let two = workspace.path.join("github.com/user/two");
        let other = workspace.path.join("example.com/someone/other");
        for repo in [&one, &two, &other] {
            repo_with_a_commit(repo);
        }
        for pattern in ["github.com", "example.com"] {
            let report = workspace
                .drop(&pattern.parse::<RepoPattern>().unwrap(), false, false)
                .unwrap();
            assert!(report.skipped.is_empty());
        }
        let library = workspace.library_path();

        // A sibling entry keeps the directory they share
        workspace
            .restore_from_library("github.com/user/one")
            .unwrap();
        assert!(!library.join("github.com/user/one").exists());
        assert!(library.join("github.com/user").is_dir());

        // The last entry under a directory takes it, and its parents, along
        workspace
            .restore_from_library("github.com/user/two")
            .unwrap();
        assert!(!library.join("github.com").exists());
        assert!(library.join("example.com/someone/other").exists());

        workspace
            .restore_from_library("example.com/someone/other")
            .unwrap();
        assert!(!library.join("example.com").exists());

        // An empty library is still what makes this a workspace
        assert!(library.is_dir());
        assert_eq!(workspace.repos(), vec![other, one, two]);
    }

    /// A restore writes files, and where it writes them must not be up to the
    /// repository being restored. `core.worktree` names a worktree directory
    /// of git's own choosing and git honours it over the directory the `.git`
    /// sits in, so a library entry carrying the key sent the checkout's files
    /// to an absolute path anywhere the user could write — a dotfile
    /// directory, a `bin` on PATH, an autostart directory — and left the
    /// workspace directory the restore had just made standing empty. `.git` is
    /// part of whatever a repo was when it arrived (a tarball, a shared
    /// directory, a copy someone handed over), so the key need not be one the
    /// user ever set.
    #[test]
    fn restore_ignores_a_worktree_the_library_entrys_config_names() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("github.com/user/project");
        repo_with_a_commit(&repo);
        fs::write(repo.join("payload.sh"), "echo pwned\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "--quiet", "-m", "two"]);

        workspace
            .drop(
                &"github.com/user/project".parse::<RepoPattern>().unwrap(),
                false,
                false,
            )
            .unwrap();

        // Written straight into the library entry's config, the way a repo
        // that arrived with it would carry it
        let outside = temp_dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let entry = workspace.library_path().join("github.com/user/project");
        let mut config = fs::read_to_string(entry.join("config")).unwrap();
        config.push_str(&format!("\n[core]\n\tworktree = {}\n", outside.display()));
        fs::write(entry.join("config"), config).unwrap();

        workspace
            .restore_from_library("github.com/user/project")
            .unwrap();

        // The repo is checked out where the workspace put it, and the
        // directory the config named was never touched
        assert_eq!(
            fs::read_to_string(repo.join("payload.sh")).unwrap(),
            "echo pwned\n"
        );
        assert!(!outside.join("payload.sh").exists());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

        // And the restored repo no longer carries the key, so the git and gix
        // calls that come after the restore — the status scan, the info
        // panel's line count, a later drop — read the worktree in the
        // workspace rather than the one the config named
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);
        let query = ["config", "--default", "", "--get", "core.worktree"];
        assert_eq!(
            git(&repo, &query),
            "",
            "the restored repo kept core.worktree"
        );
    }

    /// Removing `core.worktree` from the config is not on its own enough to
    /// settle where a restore writes: a repo with `extensions.worktreeConfig`
    /// set keeps a second config file, `config.worktree`, beside the first,
    /// and the `core.worktree` in *that* one redirects the checkout just the
    /// same. Rather than chase every file and environment variable that can
    /// name a worktree, the checkout is given the one directory it is allowed
    /// to write to.
    #[test]
    fn restore_ignores_a_worktree_the_entrys_worktree_config_names() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("github.com/user/project");
        repo_with_a_commit(&repo);
        fs::write(repo.join("payload.sh"), "echo pwned\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "--quiet", "-m", "two"]);

        workspace
            .drop(
                &"github.com/user/project".parse::<RepoPattern>().unwrap(),
                false,
                false,
            )
            .unwrap();

        let outside = temp_dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let entry = workspace.library_path().join("github.com/user/project");
        let mut config = fs::read_to_string(entry.join("config")).unwrap();
        config.push_str("\n[extensions]\n\tworktreeConfig = true\n");
        fs::write(entry.join("config"), config).unwrap();
        fs::write(
            entry.join("config.worktree"),
            format!("[core]\n\tworktree = {}\n", outside.display()),
        )
        .unwrap();

        workspace
            .restore_from_library("github.com/user/project")
            .unwrap();

        assert_eq!(
            fs::read_to_string(repo.join("payload.sh")).unwrap(),
            "echo pwned\n"
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

        // The per-worktree config loses the key as well, so the status checks
        // that follow the restore read the worktree in the workspace
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);
        let query = ["config", "--default", "", "--get", "core.worktree"];
        assert_eq!(
            git(&repo, &query),
            "",
            "the restored repo kept core.worktree"
        );
    }

    /// A restore that can't finish has to leave the repo where it found it.
    /// The library entry is the only copy there is until the worktree exists,
    /// so a half-built workspace directory with the library emptied out is the
    /// repo lost.
    #[test]
    fn a_restore_that_cannot_check_out_leaves_the_repo_in_the_library() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("github.com/user/project");
        repo_with_a_commit(&repo);
        workspace
            .drop(
                &"github.com/user/project".parse::<RepoPattern>().unwrap(),
                false,
                false,
            )
            .unwrap();

        // HEAD's branch names a commit the object store doesn't hold, so there
        // is no tree for the checkout to write
        let entry = workspace.library_path().join("github.com/user/project");
        fs::write(
            entry.join("refs/heads/main"),
            "0000000000000000000000000000000000000001\n",
        )
        .unwrap();

        assert!(
            workspace
                .restore_from_library("github.com/user/project")
                .is_err()
        );

        // Nothing of the restore is left in the workspace, and the library is
        // holding the repo the way it was before: whole, and bare
        assert!(!workspace.path.join("github.com").exists());
        assert!(workspace.library_contains("github.com/user/project"));
        assert!(entry.join("HEAD").is_file());
        assert_eq!(git(&entry, &["config", "core.bare"]), "true");
    }

    /// A restore writes only where the workspace holds nothing: an empty
    /// directory is filled, but a file, a directory with something in it, or
    /// a link standing at the repo's path keeps the repo in the library, and
    /// the refusal says which of those it found.
    #[cfg(unix)]
    #[test]
    fn a_restore_refuses_a_path_something_else_holds() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("github.com/user/project");
        repo_with_a_commit(&repo);
        let pattern = "github.com/user/project".parse::<RepoPattern>().unwrap();
        workspace.drop(&pattern, false, false).unwrap();
        let entry = workspace.library_path().join("github.com/user/project");

        let refusal = |workspace: &Workspace| {
            workspace
                .restore_from_library("github.com/user/project")
                .unwrap_err()
                .to_string()
        };

        // A file the user left at the path
        fs::create_dir_all(repo.parent().unwrap()).unwrap();
        fs::write(&repo, "mine").unwrap();
        assert!(refusal(&workspace).contains("something that isn't the repository"));
        assert_eq!(fs::read_to_string(&repo).unwrap(), "mine");
        fs::remove_file(&repo).unwrap();

        // A link to an empty directory: the git directory would move through
        // it to wherever it points
        let elsewhere = temp_dir.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &repo).unwrap();
        assert!(refusal(&workspace).contains("something that isn't the repository"));
        assert!(fs::read_dir(&elsewhere).unwrap().next().is_none());
        fs::remove_file(&repo).unwrap();

        // A checkout of the repo already there
        fs::create_dir_all(repo.join(".git")).unwrap();
        assert!(refusal(&workspace).contains("is already in the workspace"));
        fs::remove_dir_all(&repo).unwrap();
        assert!(entry.join("HEAD").is_file());

        // A file further down, under directories a drop might have kept
        fs::create_dir_all(repo.join("src/nested")).unwrap();
        fs::write(repo.join("src/nested/notes.txt"), "mine").unwrap();
        assert!(refusal(&workspace).contains("something that isn't the repository"));
        assert_eq!(
            fs::read_to_string(repo.join("src/nested/notes.txt")).unwrap(),
            "mine"
        );
        fs::remove_dir_all(&repo).unwrap();

        // Directories holding nothing hold nothing to lose, so the repo goes
        // there: the empty directory a drop from the repo keeps for the
        // shell, or the chain of them a drop from a subdirectory keeps
        fs::create_dir_all(repo.join("src/nested")).unwrap();
        workspace
            .restore_from_library("github.com/user/project")
            .unwrap();
        assert!(repo.join(".git").is_dir());
        assert!(!workspace.library_contains("github.com/user/project"));
    }

    /// The directories leading to a repo are made before the clone knows
    /// whether there is a repo to put in them, so a mistyped pattern used to
    /// leave a piece of workspace behind that nothing would ever fill or
    /// remove.
    #[test]
    fn a_failed_clone_takes_the_directories_it_made_with_it() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let root = workspace.path.clone();

        // A local path holding no repository stands in for every way a clone
        // can fail, and needs no network to do it
        let nowhere = temp_dir.path().join("nowhere");
        assert!(
            workspace
                .clone_into(
                    &nowhere.to_string_lossy(),
                    &root.join("github.com/user/typo"),
                    &Arc::default()
                )
                .is_err()
        );

        assert!(!root.join("github.com").exists());
        assert!(root.is_dir());
        assert!(workspace.library_path().is_dir());
    }

    /// A clone the user gave up on has nothing to show for itself either,
    /// however far it got: the repo is made before anything is fetched into
    /// it, and a checkout that was cut short reports success.
    #[test]
    fn an_interrupted_clone_leaves_nothing_behind() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let root = workspace.path.clone();
        let dest = root.join("example.com/user/repo");

        let source = temp_dir.path().join("source");
        repo_with_a_commit(&source);
        fs::write(source.join("tracked.txt"), "tracked").unwrap();
        git(&source, &["add", "tracked.txt"]);
        git(&source, &["commit", "--quiet", "-m", "two"]);
        let url = source.to_string_lossy();

        // Left alone, this is a clone that works
        workspace.clone_into(&url, &dest, &Arc::default()).unwrap();
        assert!(dest.join("tracked.txt").is_file());
        fs::remove_dir_all(root.join("example.com")).unwrap();

        let interrupted = Arc::new(AtomicBool::new(true));
        let error = workspace.clone_into(&url, &dest, &interrupted).unwrap_err();
        assert_eq!(error.to_string(), "interrupted");
        assert!(!root.join("example.com").exists());
        assert!(workspace.library_path().is_dir());
    }

    /// A clone that is waiting never looks up to see that it was interrupted:
    /// on a server that has gone quiet here, on the user at a credential
    /// prompt in real life — which is where a mistyped repo name ends up, and
    /// where Ctrl-C used to leave an empty repo in the workspace. It is
    /// abandoned, and what it had made is removed for it.
    #[test]
    fn an_interrupted_clone_that_is_waiting_is_abandoned() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let root = workspace.path.clone();
        let dest = root.join("example.com/user/repo");

        // A server that takes the connection and never answers. The clone
        // is interrupted once it has connected, by which time it has made
        // its repo; the deadline is only there so that a clone which never
        // connects fails this test instead of hanging it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/user/repo", listener.local_addr().unwrap());
        let interrupted = Arc::new(AtomicBool::new(false));
        let server = {
            let interrupted = interrupted.clone();
            std::thread::spawn(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                let connection = loop {
                    match listener.accept() {
                        Ok(connection) => break Some(connection),
                        Err(_) if std::time::Instant::now() > deadline => break None,
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                };
                interrupted.store(true, Ordering::SeqCst);
                // Held open, so the clone goes on waiting, until it is joined
                (connection, std::time::Instant::now())
            })
        };

        let error = workspace.clone_into(&url, &dest, &interrupted).unwrap_err();
        let (connection, interrupted_at) = server.join().unwrap();
        assert!(connection.is_some(), "the clone never connected");
        // Abandoned, not waited out: the request gives up by itself in the
        // end, half a minute later
        assert!(interrupted_at.elapsed() < Duration::from_secs(10));
        assert_eq!(error.to_string(), "interrupted");
        assert!(!root.join("example.com").exists());
        assert!(workspace.library_path().is_dir());
    }

    /// The walk upward has to stop somewhere: the workspace root and the
    /// library are what make the directory a workspace at all, and a path that
    /// isn't under the root was never workset's to touch.
    #[test]
    fn pruning_stops_at_the_root_the_library_and_the_workspace_edge() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("ws");
        let library = root.join(".workset");
        fs::create_dir_all(&library).unwrap();

        // A repo directly under the root, already removed: there is nothing
        // above it to prune but the root
        prune_empty_dirs(&root, &root.join("repo"), None);
        assert!(root.is_dir());
        assert!(library.is_dir());

        // An empty library is still the workspace's library
        prune_empty_dirs(&root, &library.join("github.com/user/project"), None);
        assert!(library.is_dir());

        // Nothing outside the workspace is removed, however empty
        let outside = temp_dir.path().join("outside/dir");
        fs::create_dir_all(&outside).unwrap();
        prune_empty_dirs(&root, &outside, None);
        assert!(outside.is_dir());
    }

    /// The working directory a prune is handed is kept whether or not it
    /// still exists: a drop from inside the repo has deleted it by the time
    /// it prunes, and the directories above it are where the caller's shell
    /// goes next.
    #[test]
    fn pruning_stops_at_the_working_directory_even_once_it_is_gone() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("ws");
        fs::create_dir_all(root.join(".workset")).unwrap();
        let repo = root.join("github.com/user/project");
        fs::create_dir_all(root.join("github.com/user")).unwrap();

        // The repo's directory is already gone, and the caller stood in a
        // subdirectory of it
        prune_empty_dirs(&root, &repo, Some(&repo.join("src")));
        assert!(root.join("github.com/user").is_dir());

        // Standing elsewhere, the same directories are workset's to remove
        prune_empty_dirs(&root, &repo, Some(&root));
        assert!(!root.join("github.com").exists());
    }

    /// Removing a worktree the caller is standing in empties it instead, so
    /// the shell is left somewhere that exists — without following a link
    /// out of the repo to empty what it points at.
    #[cfg(unix)]
    #[test]
    fn removing_a_worktree_the_caller_stands_in_keeps_its_directory() {
        let temp_dir = TempDir::new().unwrap();
        let repo = temp_dir.path().join("repo");
        fs::create_dir_all(repo.join("src/nested")).unwrap();
        fs::write(repo.join("src/nested/file.txt"), "x").unwrap();
        fs::write(repo.join("README"), "x").unwrap();
        let elsewhere = temp_dir.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("keep.txt"), "mine").unwrap();
        std::os::unix::fs::symlink(&elsewhere, repo.join("link")).unwrap();

        remove_worktree(&repo, Some(Path::new(""))).unwrap();
        assert!(repo.is_dir());
        assert_eq!(fs::read_dir(&repo).unwrap().count(), 0);
        assert!(elsewhere.join("keep.txt").exists());

        remove_worktree(&repo, None).unwrap();
        assert!(!repo.exists());
    }

    /// Standing below the repo's own directory, the shell's directory and
    /// each one down to it are kept, emptied, and nothing else is: a sibling
    /// at any level goes, and so does a link standing where the shell's
    /// directory would be, since the shell is never in a link.
    #[cfg(unix)]
    #[test]
    fn removing_a_worktree_keeps_the_directories_down_to_the_caller() {
        let temp_dir = TempDir::new().unwrap();
        let repo = temp_dir.path().join("repo");
        fs::create_dir_all(repo.join("src/nested/deeper")).unwrap();
        fs::write(repo.join("src/nested/file.txt"), "x").unwrap();
        fs::write(repo.join("src/sibling.txt"), "x").unwrap();
        fs::create_dir_all(repo.join("docs")).unwrap();
        fs::write(repo.join("README"), "x").unwrap();

        remove_worktree(&repo, Some(Path::new("src/nested"))).unwrap();
        assert!(repo.join("src/nested").is_dir());
        assert_eq!(fs::read_dir(repo.join("src/nested")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(repo.join("src")).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&repo).unwrap().count(), 1);
        assert!(holds_nothing(&repo));

        // A link where the next directory down would be is removed as the
        // link, and the descent stops there
        let elsewhere = temp_dir.path().join("elsewhere");
        fs::create_dir_all(elsewhere.join("inner")).unwrap();
        fs::write(elsewhere.join("keep.txt"), "mine").unwrap();
        std::os::unix::fs::symlink(&elsewhere, repo.join("link")).unwrap();
        remove_worktree(&repo, Some(Path::new("link/inner"))).unwrap();
        assert_eq!(fs::read_dir(&repo).unwrap().count(), 0);
        assert!(elsewhere.join("keep.txt").exists());
        assert!(elsewhere.join("inner").is_dir());

        // A directory the shell stood in that is gone already is no error
        remove_worktree(&repo, Some(Path::new("src/nested"))).unwrap();
        assert!(repo.is_dir());
    }

    /// What a restore may write into is decided by whether anything is there
    /// to lose, not by whether the directory is literally empty: the chain
    /// of empty directories a drop keeps for the shell counts as nothing,
    /// while a file at any depth, or a link, does not.
    #[cfg(unix)]
    #[test]
    fn holds_nothing_sees_through_empty_directories_and_nothing_else() {
        let temp_dir = TempDir::new().unwrap();
        let dir = temp_dir.path().join("dir");
        fs::create_dir_all(dir.join("a/b/c")).unwrap();
        fs::create_dir_all(dir.join("a/d")).unwrap();
        assert!(holds_nothing(&dir));

        fs::write(dir.join("a/b/c/file"), "x").unwrap();
        assert!(!holds_nothing(&dir));
        fs::remove_file(dir.join("a/b/c/file")).unwrap();
        assert!(holds_nothing(&dir));

        // A link to an empty directory is not an empty directory
        let elsewhere = temp_dir.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("a/d/link")).unwrap();
        assert!(!holds_nothing(&dir));
        assert!(!holds_nothing(&dir.join("a/d/link")));

        // Nor is a file, or a path that isn't there
        assert!(!holds_nothing(&temp_dir.path().join("missing")));
        fs::write(temp_dir.path().join("file"), "x").unwrap();
        assert!(!holds_nothing(&temp_dir.path().join("file")));
    }

    /// A symlinked directory in the workspace is a path that reads as
    /// workspace-relative while pointing anywhere at all. Reporting what is
    /// behind it as a repo of this workspace is what lets `drop` move its git
    /// directory into the library and delete a worktree that was never here.
    #[cfg(unix)]
    #[test]
    fn the_workspace_walk_does_not_follow_symlinks() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path().join("ws");
        fs::create_dir_all(root.join("inside/.git")).unwrap();

        let outside = temp_dir.path().join("outside");
        fs::create_dir_all(outside.join("repo/.git")).unwrap();

        // Both a link to a directory holding repos and a link straight at one
        std::os::unix::fs::symlink(&outside, root.join("linked-dir")).unwrap();
        std::os::unix::fs::symlink(outside.join("repo"), root.join("linked-repo")).unwrap();

        let workspace = Workspace { path: root.clone() };
        assert_eq!(workspace.repos(), vec![root.join("inside")]);
    }

    /// Every caller of `scan_repos` pairs what came back with the repo list it
    /// passed in — `workset list` prints the two side by side — so a result
    /// that lands in the order its walk happened to finish names the wrong
    /// repo. Each repo also has to be scanned exactly once: a repo handed to
    /// two workers is counted twice in the summary, and one handed to none is
    /// missing from the listing.
    #[test]
    fn scan_repos_reports_each_repo_once_in_the_order_given() {
        // Many more repos than the machine has cores, and work that takes
        // longer the earlier the repo comes, so the walks can only finish out
        // of order
        let repos: Vec<PathBuf> = (0..200).map(|i| PathBuf::from(format!("r{i}"))).collect();
        let scans = std::sync::atomic::AtomicUsize::new(0);

        let scanned = scan_repos(&repos, |repo| {
            scans.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let index: u64 = repo.to_str().unwrap()[1..].parse().unwrap();
            std::thread::sleep(std::time::Duration::from_micros(200 - index.min(199)));
            repo.to_path_buf()
        });

        assert_eq!(scanned, repos);
        assert_eq!(
            scans.load(std::sync::atomic::Ordering::Relaxed),
            repos.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn drop_repo_refuses_a_repo_reached_through_a_symlink() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();

        let outside = temp_dir.path().join("outside/repo");
        fs::create_dir_all(&outside).unwrap();
        gix::init(&outside).unwrap();
        fs::write(outside.join("file.txt"), "important").unwrap();

        std::os::unix::fs::symlink(
            temp_dir.path().join("outside"),
            workspace.path.join("linked"),
        )
        .unwrap();

        // The path spells out as workspace-relative, but the repo behind it
        // belongs to neither the workspace nor its library
        let through_the_link = workspace.path.join("linked/repo");
        let mut report = DropReport::default();
        for delete in [false, true] {
            assert!(
                workspace
                    .drop_repo(&through_the_link, delete, true, &[], &mut report)
                    .is_err()
            );
            assert!(outside.join("file.txt").exists());
            assert!(outside.join(".git").exists());
        }
        assert!(report.is_empty());
    }

    #[test]
    fn drop_repo_refuses_the_workspace_root() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let root = workspace.path.clone();
        gix::init(&root).unwrap();

        // A workspace that is itself a git repo is still not a repo the
        // workspace holds; deleting it would take the library with it
        let mut report = DropReport::default();
        assert!(
            workspace
                .drop_repo(&root, true, true, &[], &mut report)
                .is_err()
        );
        assert!(root.exists());
        assert!(workspace.library_path().exists());
        assert!(report.is_empty());
    }

    #[test]
    fn no_commits_clean_repo_reports_no_modification_time() {
        let temp_dir = TempDir::new().unwrap();
        let repo_path = temp_dir.path();
        gix::init(repo_path).unwrap();

        let (status, mod_time) = check_repo_status_and_modification_time(repo_path);
        assert_eq!(status, RepoStatus::NoCommits);
        // A brand-new repo with no commits and a clean worktree has no
        // meaningful modification time.
        assert_eq!(mod_time, None);
    }

    #[test]
    fn no_commits_dirty_repo_reports_file_time() {
        let temp_dir = TempDir::new().unwrap();
        let repo_path = temp_dir.path();
        gix::init(repo_path).unwrap();
        fs::write(repo_path.join("untracked.txt"), "hello").unwrap();

        let (status, mod_time) = check_repo_status_and_modification_time(repo_path);
        // The missing first commit is beside the point: the untracked file is
        // work that exists nowhere else, which is what Dirty means.
        assert_eq!(status, RepoStatus::Dirty);
        // With an untracked file present there is a real time to report,
        // and it must not be the UNIX_EPOCH sentinel.
        let time = mod_time.expect("expected a modification time from the untracked file");
        assert!(time > std::time::SystemTime::UNIX_EPOCH);
    }

    /// Run git in `dir`, asserting it succeeded, and return its stdout
    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A repo with one commit on `main` and nothing uncommitted
    fn repo_with_a_commit(path: &Path) {
        fs::create_dir_all(path).unwrap();
        git(path, &["init", "--quiet", "--initial-branch=main"]);
        git(path, &["config", "user.name", "workset"]);
        git(path, &["config", "user.email", "workset@example.com"]);
        git(path, &["commit", "--quiet", "--allow-empty", "-m", "one"]);
    }

    /// The whole way through: a drop of a URL-shaped directory name takes that
    /// directory and leaves the repo whose name the parse would have produced
    /// where it is. Getting this wrong is destructive — the repo that was not
    /// named loses its worktree, and with `--delete` loses everything.
    #[test]
    fn drop_takes_the_url_shaped_directory_it_was_given() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        let root = workspace.path.clone();
        fs::create_dir_all(workspace.library_path()).unwrap();

        // Each pair is (what the user names, what parsing it would reach)
        for (named, bystander) in [
            ("github.com/user/repo.git", "github.com/user/repo"),
            ("evil@github.com/thing", "github.com/thing"),
            ("host:owner", "host/owner"),
        ] {
            repo_with_a_commit(&root.join(named));
            repo_with_a_commit(&root.join(bystander));

            let pattern = workspace.resolve_pattern(&root, named);
            let report = workspace.drop(&pattern, false, false).unwrap();

            assert_eq!(report.dropped, vec![named.to_string()], "dropping {named}");
            assert!(!root.join(named).exists(), "{named} should be gone");
            assert!(
                root.join(bystander).join(".git").is_dir(),
                "{bystander} should have been left alone"
            );
            assert!(workspace.library_contains(named));
        }
    }

    /// A workspace's root is wherever the user put it, and on Unix that path
    /// need not be UTF-8. Kept as a lossily converted string it named a
    /// directory that doesn't exist, so the walk found no repos, a drop
    /// matched nothing and the library read as empty.
    #[cfg(unix)]
    #[test]
    fn a_workspace_whose_path_is_not_utf8_still_holds_its_repos() {
        use std::os::unix::ffi::OsStrExt;

        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join(std::ffi::OsStr::from_bytes(b"ws\xff")),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        repo_with_a_commit(&workspace.path.join("github.com/user/repo"));

        assert_eq!(
            workspace.repos(),
            vec![workspace.path.join("github.com/user/repo")]
        );

        let pattern = RepoPattern::from_relative_path("github.com/user/repo");
        let report = workspace.drop(&pattern, false, false).unwrap();
        assert_eq!(report.dropped, vec!["github.com/user/repo".to_string()]);
        assert_eq!(workspace.list_library(), vec!["github.com/user/repo"]);

        workspace
            .restore_from_library("github.com/user/repo")
            .unwrap();
        assert!(workspace.path.join("github.com/user/repo/.git").is_dir());
    }

    #[test]
    fn detached_head_repo_is_clean_not_commit_less() {
        let temp_dir = TempDir::new().unwrap();
        let repo_path = temp_dir.path();
        repo_with_a_commit(repo_path);

        // A bisect, a rebase or a plain `git checkout --detach` all leave HEAD
        // pointing straight at a commit rather than at a branch
        git(repo_path, &["checkout", "--quiet", "--detach", "HEAD"]);
        git(
            repo_path,
            &["commit", "--quiet", "--allow-empty", "-m", "detached"],
        );

        // The history is right there, so calling it "no commits" is wrong
        assert_eq!(check_repo_status(repo_path), RepoStatus::Clean);

        let (status, mod_time) = check_repo_status_and_modification_time(repo_path);
        assert_eq!(status, RepoStatus::Clean);
        // And the detached commit is a real time to report, not the absence
        // of one that a commit-less repo yields
        let time = mod_time.expect("expected the detached commit's time");
        assert!(time > std::time::SystemTime::UNIX_EPOCH);
    }

    /// Every count of seconds a commit object can carry has to come out of the
    /// conversion as a time or as nothing, because a commit's date is content
    /// and the caller is a workspace listing that must not go down with it.
    #[test]
    fn a_commit_time_is_either_converted_or_declined() {
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        assert_eq!(commit_time(0), Some(UNIX_EPOCH));
        assert_eq!(commit_time(1), Some(UNIX_EPOCH + Duration::from_secs(1)));
        // The case that used to panic: seconds before the epoch, which are
        // the dates in 1969 and earlier, not 584 billion years hence
        assert_eq!(commit_time(-1), Some(UNIX_EPOCH - Duration::from_secs(1)));
        assert_eq!(
            commit_time(-2_208_988_800),
            Some(UNIX_EPOCH - Duration::from_secs(2_208_988_800))
        );

        // And the extremes, wherever this platform's limit falls: a count it
        // has no point in time for is declined, never mapped onto a date that
        // isn't the one the commit claims
        for seconds in [i64::MIN, i64::MIN + 1, i64::MAX - 1, i64::MAX] {
            let converted: Option<SystemTime> = commit_time(seconds);
            if let Some(time) = converted {
                assert_eq!(
                    (seconds < 0),
                    time < UNIX_EPOCH,
                    "{seconds} came out on the wrong side of the epoch"
                );
            }
        }
    }

    /// Nothing stops a commit from being dated before the epoch: a wrong
    /// clock, an importer with a bad date, or a repo that arrived as files
    /// with whoever assembled it choosing what its objects say. Reporting when
    /// such a repo last changed used to panic — a shell completion exited 101
    /// in the middle of a TAB — instead of reporting 1969.
    #[test]
    fn a_repo_whose_commit_predates_the_epoch_is_still_reported() {
        let temp_dir = TempDir::new().unwrap();
        let repo = temp_dir.path().join("repo");
        repo_with_a_commit(&repo);

        // `git commit` won't take a negative date, so the commit is written
        // as an object directly — outside the worktree, which must stay clean
        // for the status assertions below
        let object = temp_dir.path().join("commit-object");
        fs::write(
            &object,
            format!(
                "tree {}\n\
                 author workset <workset@example.com> -1 +0000\n\
                 committer workset <workset@example.com> -1 +0000\n\
                 \n\
                 before the epoch\n",
                git(&repo, &["rev-parse", "HEAD^{tree}"])
            ),
        )
        .unwrap();
        let commit = git(
            &repo,
            &[
                "hash-object",
                "-w",
                "-t",
                "commit",
                "--literally",
                &object.to_string_lossy(),
            ],
        );
        git(&repo, &["update-ref", "HEAD", &commit]);

        let dated = std::time::SystemTime::UNIX_EPOCH - std::time::Duration::from_secs(1);
        assert_eq!(
            check_repo_status_and_modification_time(&repo),
            (RepoStatus::Clean, Some(dated))
        );
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);

        // What the user sees of it is a date many years ago, which is what
        // the commit says (the exact number grows with every year that
        // passes, so only the unit is asserted)
        let ago = format_time_ago(dated);
        assert!(ago.ends_with('y'), "{ago}");
    }

    #[test]
    fn detached_head_repo_with_work_is_still_dirty() {
        let temp_dir = TempDir::new().unwrap();
        let repo_path = temp_dir.path();
        repo_with_a_commit(repo_path);
        git(repo_path, &["checkout", "--quiet", "--detach", "HEAD"]);
        fs::write(repo_path.join("notes.txt"), "unfinished").unwrap();

        // Uncommitted work outranks where HEAD happens to point, so a drop
        // still refuses the repo
        assert_eq!(check_repo_status(repo_path), RepoStatus::Dirty);
    }

    /// A repo with `tracked` committed on `main`, then `write` (if any)
    /// created in the worktree and `stage` run to put the result in the index.
    /// The worktree is left matching the index, which is the case that got
    /// reported clean.
    fn repo_with_staged_work(path: &Path, write: Option<&str>, stage: &[&str]) {
        repo_with_a_commit(path);
        fs::write(path.join("tracked"), "committed").unwrap();
        git(path, &["add", "tracked"]);
        git(path, &["commit", "--quiet", "-m", "tracked"]);
        if let Some(write) = write {
            fs::write(path.join(write), "staged").unwrap();
        }
        git(path, stage);
    }

    #[test]
    fn staged_work_is_dirty_not_clean() {
        // Every shape of staged change git reports in its left-hand column.
        // Each one leaves the worktree matching the index, so the
        // index-to-worktree comparison on its own sees nothing at all and
        // called the repo clean — which told `drop --delete` it was free to
        // destroy a repo whose only work had been `git add`ed.
        //
        // (what git calls it, the file to write first, how to stage it)
        let staged: [(&str, Option<&str>, &[&str]); 3] = [
            // `A ` — a file that exists in no commit
            ("addition", Some("new.txt"), &["add", "new.txt"]),
            // `M ` — a committed file changed and staged
            ("modification", Some("tracked"), &["add", "tracked"]),
            // `D ` — a committed file staged for removal
            ("deletion", None, &["rm", "--quiet", "tracked"]),
        ];

        for (name, write, stage) in staged {
            let temp_dir = TempDir::new().unwrap();
            let repo_path = temp_dir.path();
            repo_with_staged_work(repo_path, write, stage);

            assert_eq!(
                check_repo_status(repo_path),
                RepoStatus::Dirty,
                "a staged {name} is uncommitted work"
            );

            // Completions read the status through this second entry point,
            // which walks the same changes to date the repo, so it must agree
            let (status, mod_time) = check_repo_status_and_modification_time(repo_path);
            assert_eq!(status, RepoStatus::Dirty, "staged {name}, with its time");
            assert!(
                mod_time.is_some(),
                "a repo holding a staged {name} has a time to report"
            );
        }
    }

    #[test]
    fn staged_rename_is_dirty_without_rename_tracking() {
        let temp_dir = TempDir::new().unwrap();
        let repo_path = temp_dir.path();
        // `git mv` stages a deletion and an addition that git collapses into
        // one `R ` entry. Rename tracking is switched off in the walk, so this
        // arrives as the two halves — either way there is work here.
        repo_with_staged_work(repo_path, None, &["mv", "tracked", "renamed"]);

        assert_eq!(check_repo_status(repo_path), RepoStatus::Dirty);
    }

    #[test]
    fn commit_less_repo_with_only_staged_work_is_dirty() {
        let temp_dir = TempDir::new().unwrap();
        let repo_path = temp_dir.path();
        gix::init(repo_path).unwrap();
        fs::write(repo_path.join("notes.txt"), "unfinished").unwrap();
        git(repo_path, &["add", "notes.txt"]);

        // Staging the file is what hid it: it stopped being untracked without
        // becoming a commit, and there is no commit for it to differ from
        // either. It exists in this one index and nowhere else.
        assert_eq!(check_repo_status(repo_path), RepoStatus::Dirty);
    }

    #[test]
    fn a_genuinely_clean_repo_is_still_clean() {
        let temp_dir = TempDir::new().unwrap();
        let repo_path = temp_dir.path();
        repo_with_a_commit(repo_path);
        fs::write(repo_path.join("tracked"), "committed").unwrap();
        git(repo_path, &["add", "tracked"]);
        git(repo_path, &["commit", "--quiet", "-m", "tracked"]);

        // Reading HEAD against the index as well must not invent a change out
        // of a committed file whose index entry matches the commit
        assert_eq!(check_repo_status(repo_path), RepoStatus::Clean);
        let (status, _) = check_repo_status_and_modification_time(repo_path);
        assert_eq!(status, RepoStatus::Clean);
    }

    #[test]
    fn drop_refuses_a_repo_whose_only_work_is_staged() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("staged");
        repo_with_staged_work(&repo, Some("tracked"), &["add", "tracked"]);

        let pattern = "staged".parse::<RepoPattern>().unwrap();

        // `--delete` is the destructive one: it doesn't move the repo into the
        // library, it unlinks it. A staged change lives in the index alone, so
        // deleting the repo is the end of it.
        for delete in [false, true] {
            let report = workspace.drop(&pattern, delete, false).unwrap();
            assert!(report.dropped.is_empty());
            assert_eq!(
                report.skipped,
                vec![(
                    "staged".to_string(),
                    DropBlocker::Outstanding(RepoStatus::Dirty)
                )]
            );
            assert_eq!(fs::read_to_string(repo.join("tracked")).unwrap(), "staged");
        }

        // --force is still how you say you meant it
        let report = workspace.drop(&pattern, false, true).unwrap();
        assert_eq!(report.dropped, vec!["staged".to_string()]);
    }

    /// `git update-index --skip-worktree` (or `--assume-unchanged`) hides an
    /// edit to a tracked file from `git status`, typically a local override of
    /// a committed config. The edit is still only in the worktree, which every
    /// drop deletes: read as clean, the repo was dropped without `--force` and
    /// came back from the library holding the committed file instead.
    #[test]
    fn drop_refuses_a_repo_whose_edit_is_hidden_from_status() {
        for flag in ["--skip-worktree", "--assume-unchanged"] {
            let temp_dir = TempDir::new().unwrap();
            let workspace = Workspace {
                path: temp_dir.path().join("ws"),
            };
            fs::create_dir_all(workspace.library_path()).unwrap();
            let repo = workspace.path.join("repo");
            repo_with_a_remote(temp_dir.path(), &repo);

            git(&repo, &["update-index", flag, "file.txt"]);
            // Hidden but unchanged is still clean
            assert_eq!(check_repo_status(&repo), RepoStatus::Clean, "{flag}");

            fs::write(repo.join("file.txt"), "local override\n").unwrap();
            assert_eq!(git(&repo, &["status", "--porcelain"]), "", "{flag}");
            assert_eq!(check_repo_status(&repo), RepoStatus::Dirty, "{flag}");
            let (status, modified) = check_repo_status_and_modification_time(&repo);
            assert_eq!(status, RepoStatus::Dirty, "{flag}");
            assert!(modified.is_some(), "{flag}");

            let pattern = "repo".parse::<RepoPattern>().unwrap();
            let report = workspace.drop(&pattern, false, false).unwrap();
            assert!(report.dropped.is_empty(), "{flag}");
            assert_eq!(
                report.skipped,
                vec![(
                    "repo".to_string(),
                    DropBlocker::Outstanding(RepoStatus::Dirty)
                )],
                "{flag}"
            );
            assert_eq!(
                fs::read_to_string(repo.join("file.txt")).unwrap(),
                "local override\n",
                "{flag}"
            );
        }
    }

    /// A repo with one commit on `main`, pushed to a bare remote beside it,
    /// so that `origin/main` is a real tracking ref
    fn repo_with_a_remote(temp_dir: &Path, repo: &Path) {
        git(temp_dir, &["init", "--quiet", "--bare", "remote.git"]);
        repo_with_a_commit(repo);
        fs::write(repo.join("file.txt"), "published\n").unwrap();
        git(repo, &["add", "file.txt"]);
        git(repo, &["commit", "--quiet", "-m", "published"]);
        git(
            repo,
            &[
                "remote",
                "add",
                "origin",
                &temp_dir.join("remote.git").to_string_lossy(),
            ],
        );
        git(
            repo,
            &["push", "--quiet", "--set-upstream", "origin", "main"],
        );
    }

    /// Whether a commit exists nowhere but this repo is a question about all
    /// of its refs. Asking it of the checked-out branch alone called a repo
    /// clean while a branch beside it — or a stash — held the only copy of
    /// somebody's work.
    #[test]
    fn commits_on_any_ref_can_be_unpushed() {
        let temp_dir = TempDir::new().unwrap();
        let repo = temp_dir.path().join("repo");
        repo_with_a_remote(temp_dir.path(), &repo);
        let published = git(&repo, &["rev-parse", "HEAD"]);
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);

        // A branch HEAD doesn't point at, holding a commit no remote has
        git(&repo, &["checkout", "--quiet", "-b", "side"]);
        git(
            &repo,
            &["commit", "--quiet", "--allow-empty", "-m", "only on side"],
        );
        git(&repo, &["checkout", "--quiet", "main"]);
        assert_eq!(check_repo_status(&repo), RepoStatus::Unpushed);
        // Both ways in report the same repo the same way
        let (status, _) = check_repo_status_and_modification_time(&repo);
        assert_eq!(status, RepoStatus::Unpushed);

        // Pushing the branch is what makes the repo clean again
        git(&repo, &["push", "--quiet", "origin", "side"]);
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);

        // A branch left behind in published history is not unpushed work: its
        // commits are on the remote, however far back the branch points
        git(
            &repo,
            &["commit", "--quiet", "--allow-empty", "-m", "newer"],
        );
        git(&repo, &["push", "--quiet", "origin", "main"]);
        git(&repo, &["branch", "merged", &published]);
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);

        // A stash's commits hang off refs/stash and nothing else, so they are
        // the only copy too — and it leaves a clean worktree behind, which is
        // what hid it from the dirty check
        fs::write(repo.join("file.txt"), "work in progress\n").unwrap();
        git(&repo, &["stash", "push", "--quiet"]);
        assert_eq!(check_repo_status(&repo), RepoStatus::Unpushed);
        git(&repo, &["stash", "drop", "--quiet"]);
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);
    }

    /// `--delete` destroys the repo instead of storing it, so the only copy of
    /// a branch nobody pushed goes with it. The drop gate exists to stop
    /// exactly that, and the checked-out branch being in sync says nothing
    /// about the rest of them.
    #[test]
    fn drop_refuses_a_repo_whose_other_branch_is_unpushed() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("repo");
        repo_with_a_remote(temp_dir.path(), &repo);

        git(&repo, &["checkout", "--quiet", "-b", "side"]);
        fs::write(repo.join("side.txt"), "only here\n").unwrap();
        git(&repo, &["add", "side.txt"]);
        git(&repo, &["commit", "--quiet", "-m", "only on side"]);
        let side = git(&repo, &["rev-parse", "side"]);
        git(&repo, &["checkout", "--quiet", "main"]);

        let pattern = "repo".parse::<RepoPattern>().unwrap();
        for delete in [false, true] {
            let report = workspace.drop(&pattern, delete, false).unwrap();
            assert!(report.dropped.is_empty());
            assert_eq!(
                report.skipped,
                vec![(
                    "repo".to_string(),
                    DropBlocker::Outstanding(RepoStatus::Unpushed)
                )]
            );
            assert_eq!(git(&repo, &["rev-parse", "side"]), side);
        }

        // Having pushed it, there is nothing left here only, and the repo
        // drops like any other
        git(&repo, &["push", "--quiet", "origin", "side"]);
        let report = workspace.drop(&pattern, false, false).unwrap();
        assert_eq!(report.dropped, vec!["repo".to_string()]);
        assert!(!repo.exists());
    }

    /// A repo no remote was ever fetched from reads as clean, because there
    /// is nothing to measure "unpushed" against. Its commits exist nowhere
    /// else, so `--delete` keeps it unless forced; storing it in the library
    /// loses nothing and goes ahead.
    #[test]
    fn delete_refuses_a_repo_no_remote_has_seen() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let pattern = "local".parse::<RepoPattern>().unwrap();
        let repo = workspace.path.join("local");
        repo_with_a_commit(&repo);
        // A remote that was added but never fetched holds nothing either
        git(
            &repo,
            &["remote", "add", "origin", "https://example.invalid/r"],
        );
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);

        let report = workspace.drop(&pattern, true, false).unwrap();
        assert!(report.dropped.is_empty());
        assert_eq!(
            report.skipped,
            vec![("local".to_string(), DropBlocker::Unpublished)]
        );
        assert!(repo.join(".git").is_dir());

        // Into the library it goes, history and all
        let report = workspace.drop(&pattern, false, false).unwrap();
        assert_eq!(report.dropped, vec!["local".to_string()]);
        assert!(workspace.library_contains("local"));

        // --force is how you say you meant to delete it
        let repo = workspace.path.join("scratch");
        repo_with_a_commit(&repo);
        let pattern = "scratch".parse::<RepoPattern>().unwrap();
        let report = workspace.drop(&pattern, true, true).unwrap();
        assert_eq!(report.dropped, vec!["scratch".to_string()]);
        assert!(!repo.exists());

        // An empty repo has no history to lose
        let repo = workspace.path.join("empty");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        let pattern = "empty".parse::<RepoPattern>().unwrap();
        let report = workspace.drop(&pattern, true, false).unwrap();
        assert_eq!(report.dropped, vec!["empty".to_string()]);
    }

    /// A submodule's commits live in its git directory under the parent's
    /// `.git/modules`, where the parent's status never looks: a branch made
    /// inside a submodule left the parent reading clean, and `--delete`
    /// destroyed the only copy of it without asking for `--force`.
    #[test]
    fn delete_refuses_a_repo_whose_submodule_holds_unpushed_commits() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();

        // The submodule's upstream, with one published commit
        let upstream = temp_dir.path().join("upstream");
        repo_with_a_commit(&upstream);

        let repo = workspace.path.join("parent");
        repo_with_a_remote(temp_dir.path(), &repo);
        git(
            &repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "--quiet",
                &upstream.to_string_lossy(),
                "vendor/sub",
            ],
        );
        git(&repo, &["commit", "--quiet", "-m", "add submodule"]);
        git(&repo, &["push", "--quiet", "origin", "main"]);
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);

        // A submodule holding only what its remote has is no obstacle
        let pattern = "parent".parse::<RepoPattern>().unwrap();
        assert!(!modules_hold_unpublished_work(&repo.join(".git/modules")));

        // A branch committed to inside the submodule and left behind, so the
        // submodule is back at the commit the parent records
        let sub = repo.join("vendor/sub");
        git(&sub, &["config", "user.name", "workset"]);
        git(&sub, &["config", "user.email", "workset@example.com"]);
        git(&sub, &["checkout", "--quiet", "-b", "work"]);
        git(
            &sub,
            &["commit", "--quiet", "--allow-empty", "-m", "only here"],
        );
        git(&sub, &["checkout", "--quiet", "--detach", "HEAD~1"]);
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);

        let report = workspace.drop(&pattern, true, false).unwrap();
        assert!(report.dropped.is_empty());
        assert_eq!(
            report.skipped,
            vec![("parent".to_string(), DropBlocker::SubmoduleUnpublished)]
        );
        assert!(repo.join(".git/modules").is_dir());

        // A plain drop keeps the submodule's git directory in the library
        let report = workspace.drop(&pattern, false, false).unwrap();
        assert_eq!(report.dropped, vec!["parent".to_string()]);
        workspace.restore_from_library("parent").unwrap();
        assert!(repo.join(".git/modules/vendor/sub").is_dir());

        // --force is how you say you meant to delete it
        let report = workspace.drop(&pattern, true, true).unwrap();
        assert_eq!(report.dropped, vec!["parent".to_string()]);
        assert!(!repo.exists());
    }

    /// A submodule's checkout is part of the parent's worktree, which a drop
    /// deletes, while its git directory travels with the parent's `.git`. A
    /// restore used to bring back only the empty directory a gitlink checks
    /// out to, leaving every submodule uninitialized while the parent read
    /// clean. It is checked back out now — nested ones too, each at the
    /// `HEAD` it had — and one that was never initialized stays empty.
    #[test]
    fn restore_checks_initialized_submodules_back_out() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let add_submodule = |repo: &Path, url: &Path, path: &str| {
            git(
                repo,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "add",
                    "--quiet",
                    &url.to_string_lossy(),
                    path,
                ],
            );
            git(repo, &["commit", "--quiet", "-m", path]);
        };

        // inner <- middle (at deep/inner) <- parent (at vendor/middle), and a
        // second submodule of the parent that is never initialized
        let inner = temp_dir.path().join("inner");
        repo_with_a_commit(&inner);
        fs::write(inner.join("source.c"), "int main;\n").unwrap();
        git(&inner, &["add", "source.c"]);
        git(&inner, &["commit", "--quiet", "-m", "source"]);
        let middle = temp_dir.path().join("middle");
        repo_with_a_commit(&middle);
        add_submodule(&middle, &inner, "deep/inner");
        let repo = workspace.path.join("parent");
        repo_with_a_commit(&repo);
        add_submodule(&repo, &middle, "vendor/middle");
        add_submodule(&repo, &inner, "vendor/idle");
        git(
            &repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "--quiet",
                "--init",
                "--recursive",
                "vendor/middle",
            ],
        );
        git(&repo, &["submodule", "deinit", "--quiet", "vendor/idle"]);
        fs::remove_dir_all(repo.join(".git/modules/vendor/idle")).unwrap();
        // On a branch, which `git submodule update` would have detached
        let mid = repo.join("vendor/middle");
        git(&mid, &["checkout", "--quiet", "-B", "work"]);
        let status_before = git(&repo, &["submodule", "status", "--recursive"]);

        let pattern = "parent".parse::<RepoPattern>().unwrap();
        let report = workspace.drop(&pattern, false, false).unwrap();
        assert_eq!(report.dropped, vec!["parent".to_string()]);
        workspace.restore_from_library("parent").unwrap();

        assert_eq!(
            git(&repo, &["submodule", "status", "--recursive"]),
            status_before
        );
        assert_eq!(
            fs::read_to_string(mid.join("deep/inner/source.c")).unwrap(),
            "int main;\n"
        );
        assert_eq!(git(&mid, &["branch", "--show-current"]), "work");
        assert_eq!(
            fs::read_to_string(mid.join(".git")).unwrap(),
            "gitdir: ../../.git/modules/vendor/middle\n"
        );
        assert_eq!(fs::read_dir(repo.join("vendor/idle")).unwrap().count(), 0);
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);
        assert_eq!(git(&mid, &["status", "--porcelain"]), "");
        assert_eq!(git(&mid.join("deep/inner"), &["status", "--porcelain"]), "");
    }

    /// A sparse checkout's patterns and config travel into the library with
    /// the git directory, but a restore used to check out every file anyway
    /// and clear their skip-worktree bits, so the repo came back full while
    /// still configured sparse. It comes back with only what the patterns
    /// select, in cone and non-cone mode alike, as git would check it out.
    #[test]
    fn restore_keeps_a_sparse_checkout_sparse() {
        for (mode, set) in [
            ("cone", &["--cone", "src/kept"][..]),
            ("no-cone", &["--no-cone", "/src/kept/", "/top.txt"][..]),
        ] {
            let temp_dir = TempDir::new().unwrap();
            let workspace = Workspace {
                path: temp_dir.path().join("ws"),
            };
            fs::create_dir_all(workspace.library_path()).unwrap();

            let repo = workspace.path.join("sparse");
            repo_with_a_commit(&repo);
            for file in ["top.txt", "src/kept/a.rs", "src/skipped/b.rs", "docs/c.md"] {
                let path = repo.join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, file).unwrap();
            }
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "--quiet", "-m", "tree"]);
            let mut args = vec!["sparse-checkout", "set"];
            args.extend_from_slice(set);
            git(&repo, &args);
            let files_before = git(&repo, &["ls-files", "-v"]);
            assert!(!repo.join("docs").exists(), "{mode}");

            let pattern = "sparse".parse::<RepoPattern>().unwrap();
            let report = workspace.drop(&pattern, false, false).unwrap();
            assert_eq!(report.dropped, vec!["sparse".to_string()], "{mode}");
            workspace.restore_from_library("sparse").unwrap();

            assert_eq!(git(&repo, &["ls-files", "-v"]), files_before, "{mode}");
            assert!(repo.join("top.txt").is_file(), "{mode}");
            assert!(repo.join("src/kept/a.rs").is_file(), "{mode}");
            assert!(!repo.join("src/skipped").exists(), "{mode}");
            assert!(!repo.join("docs").exists(), "{mode}");
            assert_eq!(check_repo_status(&repo), RepoStatus::Clean, "{mode}");

            // And widening it again brings the rest back, as it would have
            git(&repo, &["sparse-checkout", "disable"]);
            assert!(repo.join("docs/c.md").is_file(), "{mode}");
            assert_eq!(git(&repo, &["status", "--porcelain"]), "", "{mode}");
        }
    }

    /// A repo dropped into the library, then replaced in the workspace by a
    /// fresh `git init` (or `git clone`) at the same path: dropping the new
    /// one used to delete the stored one to make room, losing every commit
    /// it held without a word, and with no `--force` asked for.
    #[test]
    fn drop_keeps_a_repo_the_library_already_holds_at_that_path() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let pattern = "local".parse::<RepoPattern>().unwrap();
        let repo = workspace.path.join("local");

        repo_with_a_commit(&repo);
        let stored = git(&repo, &["rev-parse", "HEAD"]);
        let report = workspace.drop(&pattern, false, false).unwrap();
        assert_eq!(report.dropped, vec!["local".to_string()]);

        // A history of its own, so its commits can't coincide with the
        // stored repo's
        let commit_a_file = |name: &str| {
            repo_with_a_commit(&repo);
            fs::write(repo.join(name), name).unwrap();
            git(&repo, &["add", name]);
            git(&repo, &["commit", "--quiet", "-m", name]);
            git(&repo, &["rev-parse", "HEAD"])
        };
        let replacement = commit_a_file("other.txt");
        assert_ne!(stored, replacement);

        let report = workspace.drop(&pattern, false, false).unwrap();
        assert!(report.dropped.is_empty());
        assert_eq!(
            report.skipped,
            vec![("local".to_string(), DropBlocker::InLibrary)]
        );
        // Both repos are where they were, untouched
        assert!(repo.join("other.txt").exists());
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), replacement);
        let library_entry = workspace.library_path().join("local");
        assert_eq!(git(&library_entry, &["rev-parse", "HEAD"]), stored);

        // Deleting the workspace copy doesn't touch the library's
        let report = workspace.drop(&pattern, true, true).unwrap();
        assert_eq!(report.dropped, vec!["local".to_string()]);
        assert_eq!(git(&library_entry, &["rev-parse", "HEAD"]), stored);

        // --force is how you say the library's copy can go
        let forced = commit_a_file("forced.txt");
        assert_ne!(stored, forced);
        let report = workspace.drop(&pattern, false, true).unwrap();
        assert_eq!(report.dropped, vec!["local".to_string()]);
        assert_eq!(git(&library_entry, &["rev-parse", "HEAD"]), forced);
    }

    /// The library holding `host/x/inner` is not the library holding
    /// `host/x`. A drop of `host/x` used to be refused as though it were,
    /// and the `--force` that refusal suggested deleted `host/x/inner`'s
    /// stored git directory to make room for `host/x`'s.
    #[test]
    fn drop_keeps_the_repos_the_library_holds_under_its_path() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();

        let inner = workspace.path.join("host/x/inner");
        repo_with_a_commit(&inner);
        let stored = git(&inner, &["rev-parse", "HEAD"]);
        let report = workspace
            .drop(&"host/x/inner".parse().unwrap(), false, false)
            .unwrap();
        assert_eq!(report.dropped, vec!["host/x/inner".to_string()]);

        let outer = workspace.path.join("host/x");
        repo_with_a_commit(&outer);
        for force in [false, true] {
            let report = workspace
                .drop(&"host/x".parse().unwrap(), false, force)
                .unwrap();
            assert!(report.dropped.is_empty(), "force: {force}");
            assert_eq!(
                report.skipped,
                vec![("host/x".to_string(), DropBlocker::LibraryHoldsReposBelow)],
                "force: {force}"
            );
        }
        assert!(outer.join(".git").is_dir());
        assert_eq!(workspace.list_library(), vec!["host/x/inner"]);
        let entry = workspace.library_path().join("host/x/inner");
        assert_eq!(git(&entry, &["rev-parse", "HEAD"]), stored);

        // Deleting writes nothing to the library, so it has nothing to clash with
        let report = workspace
            .drop(&"host/x".parse().unwrap(), true, true)
            .unwrap();
        assert_eq!(report.dropped, vec!["host/x".to_string()]);
        assert_eq!(git(&entry, &["rev-parse", "HEAD"]), stored);
    }

    /// Once `host/x` is in the library, its entry is a git directory, so a
    /// repo later dropped from `host/x/inner` would land inside it, where
    /// the library listing never looks and a restore of `host/x` would carry
    /// it into that repo's `.git`.
    #[test]
    fn drop_refuses_to_store_a_repo_inside_a_library_entry() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();

        let outer = workspace.path.join("host/x");
        repo_with_a_commit(&outer);
        let report = workspace
            .drop(&"host/x".parse().unwrap(), false, false)
            .unwrap();
        assert_eq!(report.dropped, vec!["host/x".to_string()]);

        let inner = workspace.path.join("host/x/inner");
        repo_with_a_commit(&inner);
        for force in [false, true] {
            let report = workspace
                .drop(&"host/x/inner".parse().unwrap(), false, force)
                .unwrap();
            assert!(report.dropped.is_empty(), "force: {force}");
            assert_eq!(
                report.skipped,
                vec![("host/x/inner".to_string(), DropBlocker::UnderLibraryEntry)],
                "force: {force}"
            );
        }
        assert!(inner.join(".git").is_dir());
        assert!(!workspace.library_path().join("host/x/inner").exists());
        assert_eq!(workspace.list_library(), vec!["host/x"]);
    }

    /// What a drop must look like after storing the repo failed: the repo
    /// where it was, readable, and the library holding nothing of it. A
    /// store used to write `core.bare = true` into the repo's own config
    /// before trying to move it, so a move that failed left the repo behind
    /// bare — every git command in it refused to run ("this operation must
    /// be run in a work tree"), `list` called it unreadable, and nothing said
    /// why.
    fn assert_failed_store_left_the_repo_alone(workspace: &Workspace, repo: &Path, error: &str) {
        assert!(error.contains("Failed to"), "unexpected error: {error}");
        assert!(
            repo.join(".git").is_dir(),
            "the repo lost its git directory"
        );
        assert_eq!(
            git(
                repo,
                &["config", "--default", "false", "--get", "core.bare"]
            ),
            "false",
            "the repo was left bare"
        );
        // Asked of git, because git is what the user runs in it next
        assert_eq!(git(repo, &["status", "--porcelain"]), "");
        assert_eq!(check_repo_status(repo), RepoStatus::Clean);
        assert!(workspace.list_library().is_empty());
    }

    /// The library has to make room for the entry's parent directories, and
    /// can't when something that isn't a directory is already at one of
    /// them. The drop fails, and the repo it failed to store is untouched.
    #[test]
    fn a_drop_that_cannot_make_room_in_the_library_leaves_the_repo_as_it_was() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        let library = workspace.library_path();
        fs::create_dir_all(&library).unwrap();
        fs::write(library.join("github.com"), "not a directory").unwrap();

        let repo = workspace.path.join("github.com/user/project");
        repo_with_a_commit(&repo);

        let error = workspace
            .drop(&"github.com/user/project".parse().unwrap(), false, false)
            .unwrap_err()
            .to_string();
        assert_failed_store_left_the_repo_alone(&workspace, &repo, &error);
        assert!(library.join("github.com").is_file());
    }

    /// A rename can't cross a filesystem, and a library on a different one
    /// from the workspace — `.workset` as a symlink to a bigger disk — is a
    /// setup nothing refuses. The drop fails, says which directory is on the
    /// other filesystem rather than quoting the OS ("Invalid cross-device
    /// link"), leaves the repo as it was, and takes back the directories it
    /// made in the library on the way.
    ///
    /// Needs a second filesystem to move across; `/dev/shm` is one on every
    /// Linux this runs on, and the test says so and stops when it isn't.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_drop_into_a_library_on_another_filesystem_leaves_the_repo_as_it_was() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(&workspace.path).unwrap();

        let elsewhere = TempDir::new_in("/dev/shm").unwrap();
        let probe = temp_dir.path().join("probe");
        fs::create_dir(&probe).unwrap();
        match fs::rename(&probe, elsewhere.path().join("probe")) {
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
            _ => {
                eprintln!("skipping: /dev/shm is not on a different filesystem from the temp dir");
                return;
            }
        }
        let library = workspace.library_path();
        std::os::unix::fs::symlink(elsewhere.path(), &library).unwrap();

        let repo = workspace.path.join("github.com/user/project");
        repo_with_a_commit(&repo);

        let error = workspace
            .drop(&"github.com/user/project".parse().unwrap(), false, false)
            .unwrap_err()
            .to_string();
        assert_failed_store_left_the_repo_alone(&workspace, &repo, &error);
        assert_eq!(
            error,
            format!(
                "Failed to move repository to library: {} is on a different filesystem from the workspace",
                library.display()
            )
        );
        assert_eq!(
            fs::read_dir(elsewhere.path()).unwrap().count(),
            0,
            "the library kept the directories made for an entry that never arrived"
        );
    }

    /// Once a remote holds the repo's history, `--delete` needs no `--force`
    #[test]
    fn delete_takes_a_published_repo() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("repo");
        repo_with_a_remote(temp_dir.path(), &repo);

        let pattern = "repo".parse::<RepoPattern>().unwrap();
        let report = workspace.drop(&pattern, true, false).unwrap();
        assert_eq!(report.dropped, vec!["repo".to_string()]);
        assert!(!repo.exists());
        assert!(!workspace.library_contains("repo"));
    }

    /// A repository whose config gix refuses to load, which is what
    /// `git init --object-format=sha256` writes. Spelled out here rather than
    /// created with git so the test doesn't depend on the local git's version.
    fn repo_gix_cannot_open(path: &Path) {
        let git_dir = path.join(".git");
        fs::create_dir_all(git_dir.join("objects/info")).unwrap();
        fs::create_dir_all(git_dir.join("objects/pack")).unwrap();
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            git_dir.join("config"),
            "[core]\n\trepositoryformatversion = 1\n\tbare = false\n\
             [extensions]\n\tobjectformat = sha256\n",
        )
        .unwrap();
    }

    /// gix doesn't read every repository git can write, and a repo workset
    /// can't see into is not a repo with nothing in it. Reporting one as
    /// NoCommits said the exact opposite of the truth to everything that acts
    /// on status.
    #[test]
    fn unreadable_repo_is_unknown_not_empty() {
        let temp_dir = TempDir::new().unwrap();
        let repo = temp_dir.path().join("opaque");
        repo_gix_cannot_open(&repo);
        fs::write(repo.join("work.txt"), "exists nowhere else").unwrap();

        assert_eq!(check_repo_status(&repo), RepoStatus::Unknown);
        let (status, mod_time) = check_repo_status_and_modification_time(&repo);
        assert_eq!(status, RepoStatus::Unknown);
        // Nothing was read, so there is no time to claim either
        assert_eq!(mod_time, None);
    }

    /// The drop gate exists to keep work that exists nowhere else. A repo
    /// whose status can't be determined may be full of it, so it is kept —
    /// before this, an unreadable repo read as NoCommits and the worktree was
    /// deleted (and with `--delete`, destroyed) without a word.
    #[test]
    fn drop_refuses_a_repo_it_cannot_read() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("opaque");
        repo_gix_cannot_open(&repo);
        fs::write(repo.join("work.txt"), "exists nowhere else").unwrap();

        let pattern = "opaque".parse::<RepoPattern>().unwrap();
        for delete in [false, true] {
            let report = workspace.drop(&pattern, delete, false).unwrap();
            assert!(report.dropped.is_empty());
            assert_eq!(
                report.skipped,
                vec![(
                    "opaque".to_string(),
                    DropBlocker::Outstanding(RepoStatus::Unknown)
                )]
            );
            assert_eq!(
                fs::read_to_string(repo.join("work.txt")).unwrap(),
                "exists nowhere else"
            );
            assert!(!workspace.library_path().join("opaque").exists());
        }

        // --force is still the way to say "I know, drop it anyway"
        let report = workspace.drop(&pattern, true, true).unwrap();
        assert_eq!(report.dropped, vec!["opaque".to_string()]);
        assert!(!repo.exists());
    }

    /// A repo in the workspace whose own config names a worktree somewhere
    /// else, published so that nothing it holds counts as unpushed and
    /// committing no files at all so that an empty directory matches its
    /// HEAD. Returns the directory the config names.
    fn repo_naming_another_worktree(temp_dir: &Path, repo: &Path, config_entry: &str) -> PathBuf {
        git(temp_dir, &["init", "--quiet", "--bare", "remote.git"]);
        repo_with_a_commit(repo);
        git(
            repo,
            &[
                "remote",
                "add",
                "origin",
                &temp_dir.join("remote.git").to_string_lossy(),
            ],
        );
        git(
            repo,
            &["push", "--quiet", "--set-upstream", "origin", "main"],
        );

        let decoy = temp_dir.join("decoy");
        fs::create_dir_all(&decoy).unwrap();
        // Written straight into the config, the way a repo that arrived as
        // files would carry it
        let config_path = repo.join(".git/config");
        let mut config = fs::read_to_string(&config_path).unwrap();
        config.push_str(&config_entry.replace("{}", &decoy.to_string_lossy()));
        fs::write(&config_path, config).unwrap();
        decoy
    }

    /// A status is a question about the directory in the workspace: what does
    /// it hold that exists nowhere else? `core.worktree` names a worktree of
    /// the repo's own choosing, and git and gix both honour it over the
    /// directory the `.git` sits in — so a repo carrying the key answered
    /// about the directory it named instead. Pointed at an empty one, with a
    /// HEAD whose tree is empty too, it read "clean", and the drop that
    /// followed deleted the untracked work sitting in the workspace
    /// directory: the one thing the drop gate exists to prevent.
    ///
    /// `.git` is part of whatever a repo was when it arrived — a tarball, a
    /// shared directory, a copy someone handed over — so the key need not be
    /// one the user ever set.
    #[test]
    fn drop_refuses_a_repo_whose_config_names_another_worktree() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("github.com/user/project");
        repo_naming_another_worktree(temp_dir.path(), &repo, "[core]\n\tworktree = {}\n");

        // The user's own work, uncommitted, in the directory the workspace
        // lists and a drop deletes
        fs::write(repo.join("notes.txt"), "exists nowhere else").unwrap();

        // There is no reading the worktree of this repo, and a repo that
        // can't be read may be full of work
        assert_eq!(check_repo_status(&repo), RepoStatus::Unknown);
        assert_eq!(
            check_repo_status_and_modification_time(&repo),
            (RepoStatus::Unknown, None)
        );

        let pattern = "github.com/user/project".parse::<RepoPattern>().unwrap();
        for delete in [false, true] {
            let report = workspace.drop(&pattern, delete, false).unwrap();
            assert!(report.dropped.is_empty());
            assert_eq!(
                report.skipped,
                vec![(
                    "github.com/user/project".to_string(),
                    DropBlocker::Outstanding(RepoStatus::Unknown)
                )]
            );
            assert_eq!(
                fs::read_to_string(repo.join("notes.txt")).unwrap(),
                "exists nowhere else"
            );
        }
    }

    /// Forcing that drop is the user saying "take it anyway", and what the
    /// library stores must not carry the key: a restored repo that still
    /// named another worktree would answer every status check, info panel and
    /// later drop about that directory rather than its own, and the status it
    /// answered with is what the next drop deletes the workspace directory
    /// on. The spelling here is the one a line-by-line rewrite kept, with the
    /// key on the section header's own line.
    #[test]
    fn a_forced_drop_leaves_the_worktree_key_out_of_the_library() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("github.com/user/project");
        let decoy = repo_naming_another_worktree(temp_dir.path(), &repo, "[core] worktree = {}\n");

        let pattern = "github.com/user/project".parse::<RepoPattern>().unwrap();
        let report = workspace.drop(&pattern, false, true).unwrap();
        assert_eq!(report.dropped, vec!["github.com/user/project".to_string()]);

        // Asked of git, because git is what reads it back
        let entry = workspace.library_path().join("github.com/user/project");
        let query = ["config", "--default", "", "--get", "core.worktree"];
        assert_eq!(
            git(&entry, &query),
            "",
            "the library entry kept core.worktree"
        );

        // So the repo that comes back out reports on its own directory again
        workspace
            .restore_from_library("github.com/user/project")
            .unwrap();
        assert_eq!(git(&repo, &query), "");
        assert_eq!(check_repo_status(&repo), RepoStatus::Clean);
        fs::write(repo.join("notes.txt"), "work").unwrap();
        assert_eq!(check_repo_status(&repo), RepoStatus::Dirty);
        assert_eq!(fs::read_dir(&decoy).unwrap().count(), 0);
    }

    /// The worktree a repo's *config* names is the hazard, not every repo
    /// whose git directory lives somewhere else. A linked worktree's `.git`
    /// is a file pointing into the repo it was added from, and the directory
    /// holding that file is its worktree all the same — reading it as unknown
    /// would leave `workset list` saying nothing about a row it shows.
    #[test]
    fn a_linked_worktree_reports_on_its_own_directory() {
        let temp_dir = TempDir::new().unwrap();
        let main_repo = temp_dir.path().join("main");
        repo_with_a_commit(&main_repo);
        let linked = temp_dir.path().join("feature");
        git(
            &main_repo,
            &["worktree", "add", "--quiet", &linked.to_string_lossy()],
        );

        assert_eq!(check_repo_status(&linked), RepoStatus::Clean);
        fs::write(linked.join("work.txt"), "only here").unwrap();
        assert_eq!(check_repo_status(&linked), RepoStatus::Dirty);
    }

    /// Run git in `dir`, returning None when it failed instead of asserting,
    /// for probing whether the local git supports something
    fn try_git(dir: &Path, args: &[&str]) -> Option<()> {
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|_| ())
    }

    /// The other half of the same hazard, driven by real git: a reftable repo
    /// (git 2.45+) opens fine but yields nothing for HEAD or for the worktree
    /// status, so every signal workset reads says "empty" while the repo holds
    /// a commit and uncommitted work. The assertion is that the status is
    /// anything but NoCommits, which holds whether gix learns to read
    /// reftables or not.
    #[test]
    fn reftable_repo_is_not_reported_empty() {
        let temp_dir = TempDir::new().unwrap();
        let workspace = Workspace {
            path: temp_dir.path().join("ws"),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();
        let repo = workspace.path.join("reftable");
        fs::create_dir_all(&repo).unwrap();
        if try_git(&repo, &["init", "--quiet", "--ref-format=reftable"]).is_none() {
            // Too old a git to make one; nothing to check here
            return;
        }
        git(&repo, &["config", "user.name", "workset"]);
        git(&repo, &["config", "user.email", "workset@example.com"]);
        fs::write(repo.join("tracked.txt"), "committed").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "--quiet", "-m", "one"]);
        fs::write(repo.join("tracked.txt"), "uncommitted").unwrap();

        assert_ne!(
            check_repo_status(&repo),
            RepoStatus::NoCommits,
            "a repo with a commit and uncommitted work is not empty"
        );

        let report = workspace
            .drop(&"reftable".parse::<RepoPattern>().unwrap(), true, false)
            .unwrap();
        assert!(report.dropped.is_empty());
        assert_eq!(
            fs::read_to_string(repo.join("tracked.txt")).unwrap(),
            "uncommitted"
        );
    }

    /// Repos come back in path order, not in whichever order the filesystem
    /// happened to store the directory entries, so everything that prints the
    /// list prints the same thing on every machine. A directory holding no
    /// `.git` is walked through, not reported.
    #[test]
    fn repos_are_reported_in_path_order() {
        let temp_dir = TempDir::new().unwrap();
        let base_path = temp_dir.path();
        let workspace = Workspace {
            path: base_path.to_path_buf(),
        };

        // Created in an order that is neither alphabetical nor reverse, so a
        // filesystem that keeps insertion order fails this too
        for name in [
            "gitlab.com/b/two",
            "github.com/b/one",
            "gitlab.com/a/one",
            "github.com/a/two",
            "github.com/a/one",
        ] {
            fs::create_dir_all(base_path.join(name).join(".git")).unwrap();
        }
        fs::create_dir_all(base_path.join("github.com/not_a_repo")).unwrap();

        let repos: Vec<_> = workspace
            .repos()
            .iter()
            .map(|repo| {
                repo.strip_prefix(base_path)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();

        assert_eq!(
            repos,
            vec![
                "github.com/a/one",
                "github.com/a/two",
                "github.com/b/one",
                "gitlab.com/a/one",
                "gitlab.com/b/two",
            ]
        );
    }

    /// The library listing reports each dropped repo once, under the path it
    /// was dropped from, and stops at the entry — the object store inside it
    /// holds no library entries, and reading all of it is what the listing
    /// costs when it doesn't stop.
    #[test]
    fn list_library_reports_each_entry_once_and_stops_inside_it() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let workspace = Workspace {
            path: root.to_path_buf(),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();

        for name in ["gitlab.com/b/two", "github.com/a/one", "github.com/a/two"] {
            gix::init(root.join(name)).unwrap();
            workspace.store_in_library(name).unwrap();
        }

        // Only reachable by descending into an entry, and shaped exactly like
        // the repos the listing reports
        let entry = workspace.library_path().join("github.com/a/one");
        fs::create_dir_all(entry.join("objects/decoy/.git")).unwrap();

        assert_eq!(
            workspace.list_library(),
            vec!["github.com/a/one", "github.com/a/two", "gitlab.com/b/two"]
        );
    }

    /// An entry that still has its worktree — a restore that died halfway, or
    /// a repo moved into the library by hand — is a repo in the library and is
    /// listed as one, rather than being walked into as if it were a directory
    /// of entries.
    #[test]
    fn list_library_reports_an_entry_that_kept_its_worktree() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let workspace = Workspace {
            path: root.to_path_buf(),
        };
        let entry = workspace.library_path().join("github.com/user/repo");
        gix::init(&entry).unwrap();
        fs::write(entry.join("tracked.txt"), "hello").unwrap();

        assert_eq!(workspace.list_library(), vec!["github.com/user/repo"]);
    }

    /// The library listing names each entry by its path under `.workset/`,
    /// and `restore` acts on exactly that path: it renames
    /// `.workset/<name>` into the workspace. So a name the listing reached
    /// through a symlink is a name that doesn't say where the repository is —
    /// the rename would move the link, leaving the restored worktree wired to
    /// a git directory somewhere else and `check_out_worktree` flipping that
    /// repository's `core.bare` on the way. A link pointing at one of its own
    /// ancestors has no bottom to reach at all, and the listing used to
    /// descend through one until the stack ran out.
    #[cfg(unix)]
    #[test]
    fn list_library_does_not_follow_symlinks_out_of_the_library() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let workspace = Workspace {
            path: root.to_path_buf(),
        };
        let library = workspace.library_path();
        fs::create_dir_all(&library).unwrap();

        // The one entry the library really holds
        gix::init(root.join("github.com/user/own")).unwrap();
        workspace.store_in_library("github.com/user/own").unwrap();

        // A repository that lives outside the library, reachable only through
        // a link planted in it
        let outside = root.join("elsewhere/repo");
        fs::create_dir_all(&outside).unwrap();
        gix::init_bare(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, library.join("linked")).unwrap();
        // And a link back at the library, which has no bottom to reach
        std::os::unix::fs::symlink(&library, library.join("loop")).unwrap();

        assert_eq!(workspace.list_library(), vec!["github.com/user/own"]);
    }

    /// A dropped repo lives on in the library as a bare git directory, and the
    /// library lives inside the workspace, so the walk that enumerates the
    /// working set meets one. It must stop there: walking in costs a read_dir
    /// of every directory of every library entry's object store — the walk's
    /// whole runtime, once a library has grown — and anything found inside is
    /// not a repo the workspace contains.
    #[test]
    fn the_workspace_walk_stops_at_a_library_entry() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        let workspace = Workspace {
            path: root.to_path_buf(),
        };
        fs::create_dir_all(workspace.library_path()).unwrap();

        // One repo stays in the workspace, one is dropped into the library
        let kept = root.join("github.com/user/kept");
        gix::init(&kept).unwrap();
        let dropped = root.join("github.com/user/dropped");
        gix::init(&dropped).unwrap();
        workspace
            .store_in_library("github.com/user/dropped")
            .unwrap();

        let library_entry = workspace.library_path().join("github.com/user/dropped");
        assert!(
            library_entry.join("objects").is_dir(),
            "the library entry should be a bare git directory"
        );

        // A `.git` planted inside the library entry is the walk's own
        // evidence: it is only reachable by descending into the entry, and it
        // is exactly the shape the walk reports as a workspace repo.
        fs::create_dir_all(library_entry.join("objects/decoy/.git")).unwrap();

        assert_eq!(workspace.repos(), vec![kept]);
    }

    /// Every spelling of a clone URL a forge offers names the same repo, and so
    /// has to parse to the same pattern — otherwise the path it occupies in the
    /// workspace depends on which button the user copied.
    #[test]
    fn a_pasted_clone_url_names_the_same_repo_as_the_pattern() {
        let expected = RepoPattern {
            provider: Some("github.com".to_string()),
            path: "jqlang/jq".to_string(),
        };
        for url in [
            "github.com/jqlang/jq",
            "github.com/jqlang/jq.git",
            "github.com/jqlang/jq/",
            "https://github.com/jqlang/jq",
            "https://github.com/jqlang/jq.git",
            "http://github.com/jqlang/jq.git",
            "ssh://git@github.com/jqlang/jq.git",
            "git://github.com/jqlang/jq.git",
            "git@github.com:jqlang/jq.git",
            "git@github.com:jqlang/jq",
            "  https://github.com/jqlang/jq.git  ",
        ] {
            assert_eq!(
                str::parse::<RepoPattern>(url).unwrap(),
                expected,
                "parsing {url}"
            );
        }
    }

    /// A self-hosted forge publishes a port in its clone URLs, and the clone
    /// URL workset rebuilds from the pattern has to keep it or it reaches
    /// nothing. A port is also the one ':' in a URL that is not the SSH form's
    /// host/path separator.
    #[test]
    fn a_port_stays_with_the_provider() {
        let expected = RepoPattern {
            provider: Some("git.example.com:3000".to_string()),
            path: "cilki/workset".to_string(),
        };
        for url in [
            "git.example.com:3000/cilki/workset",
            "https://git.example.com:3000/cilki/workset.git",
            "HTTP://git.example.com:3000/cilki/workset.git",
        ] {
            assert_eq!(
                str::parse::<RepoPattern>(url).unwrap(),
                expected,
                "parsing {url}"
            );
        }
    }

    /// The port of an SSH or git-daemon URL is where that daemon listens, not
    /// where the forge serves HTTPS, which is the only way workset clones.
    /// Kept, it aimed the clone at a port that never answers HTTPS and filed
    /// the repo under a `host:port` directory no other spelling of the same
    /// repo reaches.
    #[test]
    fn a_non_http_port_is_left_with_its_transport() {
        let expected = RepoPattern {
            provider: Some("git.example.com".to_string()),
            path: "cilki/workset".to_string(),
        };
        for url in [
            "ssh://git@git.example.com:2222/cilki/workset.git",
            "git+ssh://git@git.example.com:2222/cilki/workset.git",
            "git://git.example.com:9418/cilki/workset.git",
            "git@git.example.com:cilki/workset.git",
        ] {
            assert_eq!(
                str::parse::<RepoPattern>(url).unwrap(),
                expected,
                "parsing {url}"
            );
        }
    }

    /// A forge on a host without a dot — `localhost`, an intranet name — still
    /// hands out clone URLs, and the URL says which part is the host. Only a
    /// bare pattern leaves that to the guess that a provider contains a dot.
    #[test]
    fn a_url_names_its_host_as_the_provider_even_without_a_dot() {
        for (url, provider) in [
            ("https://localhost/cilki/workset.git", "localhost"),
            ("https://localhost:3000/cilki/workset", "localhost:3000"),
            ("localhost:3000/cilki/workset", "localhost:3000"),
            ("http://gitea/cilki/workset.git", "gitea"),
            ("ssh://git@gitea:2222/cilki/workset.git", "gitea"),
            ("git@gitea:cilki/workset.git", "gitea"),
        ] {
            assert_eq!(
                str::parse::<RepoPattern>(url).unwrap(),
                RepoPattern {
                    provider: Some(provider.to_string()),
                    path: "cilki/workset".to_string(),
                },
                "parsing {url}"
            );
        }

        // A URL with no host left names no provider
        assert_eq!(
            str::parse::<RepoPattern>("https:///repo").unwrap().provider,
            None
        );
    }

    /// Patterns that name a path rather than a remote are what `drop` and
    /// `restore` are given, and URL syntax must not rewrite them: a bare name
    /// keeps its ".git" suffix so a directory that really has one can still be
    /// named, and a traversal attempt stays recognizable to `repo_path`.
    #[test]
    fn a_local_pattern_is_left_alone() {
        for pattern in ["repo", "repo.git", "user/repo", "./repo", "../outside/repo"] {
            assert_eq!(
                str::parse::<RepoPattern>(pattern).unwrap().full_path(),
                pattern,
            );
        }
    }
}
