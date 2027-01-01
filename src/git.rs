//! How the app runs git. Commands that only read a repository get a fixed
//! environment: no network, no index writes, and helper programs from the
//! person's own settings rather than the repository's. Commands that change a
//! checkout or talk to a remote run as they would in a terminal.

use std::collections::HashMap;
use std::process::Command;

/// Reads never fetch (older Git knows only the protocol list) or refresh the index.
const ENV: &[(&str, &str)] = &[("GIT_NO_LAZY_FETCH", "1"), ("GIT_ALLOW_PROTOCOL", "none"), ("GIT_OPTIONAL_LOCKS", "0")];
const CONFIG: &[&str] = &["-c", "core.fsmonitor=false", "-c", "diff.autoRefreshIndex=false"];

/// Settings that name a helper a read may start, or that require one.
const HELPERS: &str = r"^(filter\..*\.(clean|smudge|process|required)|diff\.(external|.*\.(command|textconv))|log\.showsignature)$";

/// They fill a checkout, record files as the repository asks, or use a remote.
const CHANGES: &[&str] = &[
    "add", "am", "apply", "bisect", "checkout", "checkout-index", "cherry-pick", "clean", "clone", "commit", "fetch", "gc",
    "hash-object", "init", "lfs", "ls-remote", "maintenance", "merge", "mv", "pull", "push", "read-tree", "rebase", "remote", "repack",
    "reset", "restore", "revert", "rm", "sparse-checkout", "stash", "submodule", "switch", "update-index",
];

/// They never look at file contents, so no helper can apply.
const REFS: &[&str] = &["branch", "config", "for-each-ref", "merge-base", "rev-list", "rev-parse", "show-ref", "symbolic-ref", "worktree"];

#[derive(Debug, PartialEq)]
pub struct Plan {
    pub env: &'static [(&'static str, &'static str)],
    pub args: Vec<String>,
}

pub fn is_git(program: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program).to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name) == "git"
}

/// Where the subcommand is, past git's own options.
fn subcommand(args: &[String]) -> Option<usize> {
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        if !arg.starts_with('-') {
            return Some(i);
        }
        let takes_value = matches!(arg.as_str(), "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" | "--config-env" | "--attr-source");
        i += 1 + usize::from(takes_value);
    }
    None
}

/// What to run for `git args`. `read` runs git with the given environment and
/// arguments in the same place, and returns its exit code, output and errors.
pub fn plan(args: &[String], read: impl FnOnce(&Plan) -> Result<(i32, String, String), String>) -> Result<Plan, String> {
    let at = subcommand(args);
    let name = at.map_or("", |i| args[i].as_str());
    let listing = name == "worktree" && at.and_then(|i| args.get(i + 1)).is_some_and(|a| a == "list");
    if CHANGES.contains(&name) || (name == "worktree" && !listing) {
        return Ok(Plan { env: &[], args: args.to_vec() });
    }
    let fixed = CONFIG.iter().map(|s| (*s).to_owned());
    let Some(at) = at.filter(|_| !REFS.contains(&name)) else {
        return Ok(Plan { env: ENV, args: fixed.chain(args.iter().cloned()).collect() });
    };

    let (options, rest) = args.split_at(at);
    let query = ["config", "--show-scope", "-z", "--get-regexp", HELPERS].map(str::to_owned);
    let (code, out, err) = read(&Plan { env: ENV, args: options.iter().cloned().chain(query).collect() })?;
    let own = match code {
        0 => own_helpers(&out)?,
        1 => Vec::new(), // none set, or not a repository
        129 => return Err("Herdr needs Git 2.26 or newer to read this repository.".into()),
        _ => return Err(format!("git config failed: {}", err.trim())),
    };

    let mut planned: Vec<String> = fixed.collect();
    let mut drivers = false;
    for (key, value) in own {
        // An empty diff command is an error to git; the flags below turn them off.
        if key.starts_with("diff.") {
            drivers = true;
        } else {
            planned.extend(["-c".into(), format!("{key}={value}")]);
        }
    }
    planned.extend(options.iter().cloned());
    planned.push(rest[0].clone());
    // Before the caller's own flags, so those win.
    if matches!(name, "diff" | "diff-files" | "diff-index" | "status") {
        // Git looks inside a submodule with that submodule's settings.
        planned.push("--ignore-submodules=dirty".into());
    }
    if drivers && matches!(name, "diff" | "diff-files" | "diff-index" | "diff-tree" | "log" | "show") {
        planned.push("--no-ext-diff".into());
    }
    if drivers && matches!(name, "blame" | "diff" | "diff-files" | "diff-index" | "diff-tree" | "log" | "show") {
        planned.push("--no-textconv".into());
    }
    planned.extend(rest[1..].iter().cloned());
    Ok(Plan { env: ENV, args: planned })
}

/// The helper settings a repository makes itself, each with the value the
/// person's own settings give it (or none).
fn own_helpers(listing: &str) -> Result<Vec<(String, String)>, String> {
    let mut theirs = HashMap::new();
    let mut own: Vec<String> = Vec::new();
    // `-z`: scope NUL key LF value NUL.
    let mut fields = listing.split('\0');
    while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        if matches!(scope, "local" | "worktree") {
            if !own.iter().any(|k| k == key) {
                own.push(key.to_owned());
            }
        } else {
            theirs.insert(key, value);
        }
    }
    own.into_iter()
        .map(|key| {
            // `-c` ends the name at the first "=".
            if key.contains('=') && !key.starts_with("diff.") {
                return Err(format!("This repository's setting {key:?} has an unsupported name."));
            }
            let none = if key.ends_with(".required") || key == "log.showsignature" { "false" } else { "" };
            let value = theirs.get(key.as_str()).copied().unwrap_or(none).to_owned();
            Ok((key, value))
        })
        .collect()
}

/// Git on this computer, for reads that never look at file contents.
pub fn command() -> Command {
    let mut cmd = crate::spawn::command("git");
    cmd.envs(ENV.iter().copied()).args(CONFIG);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    fn planned(args: &[&str], settings: &str) -> Result<Plan, String> {
        plan(&strings(args), |_| Ok((i32::from(settings.is_empty()), settings.to_owned(), String::new())))
    }

    #[test]
    fn git_is_known_by_its_file_name() {
        for program in ["git", "/usr/bin/git", r"C:\Program Files\Git\cmd\git.exe", "Git.EXE"] {
            assert!(is_git(program), "{program}");
        }
        for program in ["git-lfs", "hc", "sh", "/git/sh"] {
            assert!(!is_git(program), "{program}");
        }
    }

    #[test]
    fn commands_that_change_a_checkout_run_as_given() {
        for args in [
            &["add", "-A"][..], &["commit", "-m", "x"], &["-C", "/r", "fetch"], &["clone", "u"],
            &["worktree", "add", "/w", "b"], &["worktree", "remove", "/w"], &["-c", "a.b=c", "stash"],
        ] {
            let plan = plan(&strings(args), |_| panic!("asked for settings")).unwrap();
            assert_eq!(plan, Plan { env: &[], args: strings(args) });
        }
    }

    #[test]
    fn ref_reads_need_no_settings() {
        for args in [&["rev-parse", "HEAD"][..], &["--git-dir", "add", "rev-list", "--all"], &["worktree", "list"], &["--version"]] {
            let plan = plan(&strings(args), |_| panic!("asked for settings")).unwrap();
            assert_eq!(plan.env, ENV);
            assert_eq!(plan.args[CONFIG.len()..], strings(args)[..]);
        }
    }

    #[test]
    fn helpers_come_from_the_persons_settings() {
        let settings = "global\0filter.lfs.clean\ngit-lfs clean\0local\0filter.lfs.clean\nother\0local\0filter.x.process\np\0worktree\0filter.x.required\ntrue\0";
        let plan = planned(&["-C", "/r", "status", "--porcelain"], settings).unwrap();
        let mut expected = strings(CONFIG);
        expected.extend(strings(&["-c", "filter.lfs.clean=git-lfs clean", "-c", "filter.x.process=", "-c", "filter.x.required=false"]));
        expected.extend(strings(&["-C", "/r", "status", "--ignore-submodules=dirty", "--porcelain"]));
        assert_eq!(plan.args, expected);

        let plan = planned(&["diff", "HEAD"], "global\0diff.external\ndifft\0").unwrap();
        assert_eq!(plan.args[CONFIG.len()..], strings(&["diff", "--ignore-submodules=dirty", "HEAD"])[..]);
        let plan = planned(&["log", "-p"], "local\0diff.a=b.textconv\nx\0").unwrap();
        assert_eq!(plan.args[CONFIG.len()..], strings(&["log", "--no-ext-diff", "--no-textconv", "-p"])[..]);
    }

    #[test]
    fn unreadable_settings_stop_the_command() {
        assert!(planned(&["status"], "local\0filter.a=b.clean\nx\0").is_err());
        for code in [128, 129] {
            assert!(plan(&strings(&["status"]), |_| Ok((code, String::new(), "no".into()))).is_err());
        }
    }
}
