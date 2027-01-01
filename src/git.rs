//! How the app runs git. The commands in `READS` only look at a repository, and
//! get a fixed environment: no network, no index writes, and helper programs
//! from the person's own settings rather than the repository's. Everything else
//! runs as it would in a terminal.

use std::collections::{BTreeMap, HashMap};
use std::process::Command;

/// Reads never fetch (older Git knows only the protocol list; Git LFS has its
/// own switch) or refresh the index.
const ENV: &[(&str, &str)] = &[("GIT_NO_LAZY_FETCH", "1"), ("GIT_ALLOW_PROTOCOL", "none"), ("GIT_LFS_SKIP_SMUDGE", "1"), ("GIT_OPTIONAL_LOCKS", "0")];
const CONFIG: &[&str] = &["-c", "core.fsmonitor=false", "-c", "diff.autoRefreshIndex=false"];

const READS: &[&str] = &[
    "annotate", "blame", "branch", "cat-file", "check-attr", "check-ignore", "cherry", "config", "count-objects", "describe", "diff",
    "diff-files", "diff-index", "diff-tree", "for-each-ref", "grep", "log", "ls-files", "ls-tree", "merge-base", "name-rev",
    "range-diff", "reflog", "rev-list", "rev-parse", "shortlog", "show", "show-branch", "show-ref", "status", "symbolic-ref", "tag",
    "var", "verify-commit", "verify-tag", "version", "worktree",
];

/// They fill a checkout, record files as the repository asks, or use a remote.
/// Known here so they start without a look at the settings; a command on
/// neither list is an alias or a program of the person's.
const CHANGES: &[&str] = &[
    "add", "am", "apply", "archive", "bisect", "checkout", "checkout-index", "cherry-pick", "clean", "clone", "commit", "fetch", "gc",
    "hash-object", "init", "lfs", "ls-remote", "maintenance", "merge", "merge-tree", "mv", "notes", "pull", "push", "read-tree",
    "rebase", "remote", "repack", "reset", "restore", "revert", "rm", "sparse-checkout", "stash", "submodule", "subtree", "switch",
    "update-index", "update-ref",
];

#[derive(Debug, PartialEq)]
pub struct Plan {
    pub env: &'static [(&'static str, &'static str)],
    pub args: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub enum Step {
    Run(Plan),
    /// Git wouldn't get far: its exit code and message.
    Fail(i32, String),
}

fn refuse(why: String) -> Step {
    Step::Fail(128, format!("fatal: {why}\n"))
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

/// Whether a command on `READS` changes something after all.
fn changes(name: &str, rest: &[String]) -> bool {
    let first = rest.first().map(String::as_str);
    match name {
        "worktree" => first != Some("list"),
        "reflog" => matches!(first, Some("delete" | "drop" | "expire" | "write")),
        "symbolic-ref" => rest.iter().any(|a| a == "-d" || a == "--delete") || rest.iter().filter(|a| !a.starts_with('-')).count() > 1,
        "branch" | "tag" => !lists(name == "tag", rest),
        _ => false,
    }
}

/// Whether `git branch` or `git tag` only lists: it's told to, or it names
/// nothing to make or change. An option not known here doesn't decide.
fn lists(tag: bool, rest: &[String]) -> bool {
    // Git takes the start of a long option for the whole.
    let any = |arg: &str, options: &[&str]| {
        let long = arg.split('=').next().unwrap_or(arg);
        long.len() > 2 && options.iter().any(|option| option.starts_with(long))
    };
    let list: &[&str] = if tag {
        &["--list", "--contains", "--no-contains", "--merged", "--no-merged", "--points-at", "--verify"]
    } else {
        &["--list", "--contains", "--no-contains", "--merged", "--no-merged", "--points-at", "--show-current"]
    };
    // The next argument is theirs.
    let valued: &[&str] = if tag { &["--sort", "--format", "--message", "--file", "--local-user", "--cleanup", "--trailer"] } else { &["--sort", "--format"] };
    let mut names = false;
    let mut rest = rest.iter();
    while let Some(arg) = rest.next() {
        if arg == "--" {
            names |= rest.next().is_some();
            break;
        } else if arg.starts_with("--") {
            if any(arg, list) {
                return true;
            }
            names |= !tag && any(arg, &["--edit-description", "--set-upstream-to", "--unset-upstream"]);
            if any(arg, valued) && !arg.contains('=') {
                rest.next();
            }
        } else if let Some(flags) = arg.strip_prefix('-') {
            for (at, flag) in flags.char_indices() {
                match flag {
                    'l' => return true,
                    'n' | 'v' if tag => return true,
                    // The rest of it, or the next argument, is a message, file or name.
                    'm' | 'F' | 'u' if tag || flag == 'u' => {
                        names = true;
                        if at + 1 == flags.len() {
                            rest.next();
                        }
                        break;
                    }
                    _ => {}
                }
            }
        } else {
            names = true;
        }
    }
    !names
}

/// It never looks at file contents or signatures, so no helper can apply.
fn only_refs(name: &str, rest: &[String]) -> bool {
    match name {
        "config" | "merge-base" | "rev-parse" | "show-ref" | "symbolic-ref" | "version" | "worktree" => true,
        "for-each-ref" => !rest.iter().any(|a| a.contains("signature")),
        "rev-list" => !rest.iter().any(|a| ["--pretty", "--format", "--show", "--alt"].iter().any(|p| a.starts_with(p))),
        _ => false,
    }
}

/// What to do for `git args`. `read` runs git with the given environment and
/// arguments in the same place, and returns its exit code, output and errors.
pub fn plan(args: &[String], read: impl Fn(&Plan) -> Result<(i32, String, String), String>) -> Result<Step, String> {
    let mut args = args.to_vec();
    let mut settings = None;
    // An alias may name another alias.
    for _ in 0..8 {
        let Some(at) = subcommand(&args) else {
            return Ok(Step::Run(Plan { env: ENV, args: fixed().chain(args).collect() }));
        };
        let (name, rest) = (args[at].clone(), &args[at + 1..]);
        let known = READS.contains(&name.as_str());
        if CHANGES.contains(&name.as_str()) || (known && changes(&name, rest)) {
            return Ok(Step::Run(Plan { env: &[], args }));
        }
        if known && only_refs(&name, rest) {
            return Ok(Step::Run(Plan { env: ENV, args: fixed().chain(args).collect() }));
        }
        if settings.is_none() {
            settings = match Settings::read(&args[..at], &read)? {
                Ok(found) => Some(found),
                Err(step) => return Ok(step),
            };
        }
        let found = settings.as_ref().unwrap();
        if known {
            return found.plan(&args, at, &read);
        }
        let (theirs, own) = found.alias(&name);
        // A shell alias runs as it is. One that starts with its own name is for a
        // command git has, which git prefers.
        if let Some(words) = theirs.filter(|words| !words.starts_with('!')).and_then(split).filter(|words| words[0] != name) {
            // Its own options, such as `-C folder`, may name another repository.
            let elsewhere = words[0].starts_with('-');
            args.splice(at..=at, words);
            if elsewhere {
                settings = None;
            }
            continue;
        }
        // Git may take a mistyped name for a command it knows.
        let mut given = vec!["-c".to_owned(), "help.autocorrect=never".to_owned()];
        if own {
            // Git prefers its own commands, and programs such as git-absorb, to an alias.
            let known = || read(&Plan { env: ENV, args: vec!["--list-cmds=main,others".into()] }).map(|(_, out, _)| out.lines().any(|l| l == name));
            if name.contains('=') || (theirs.is_none() && !known()?) {
                return Ok(refuse(format!("'{name}' is an alias from this repository's settings. Herdr runs only your own.")));
            }
            given.extend(["-c".into(), format!("alias.{name}={}", theirs.unwrap_or_default())]);
        }
        given.extend(args);
        return Ok(Step::Run(Plan { env: &[], args: given }));
    }
    Ok(refuse("too many aliases".into()))
}

/// An alias as the words git makes of it. None: git can't split it either.
fn split(alias: &str) -> Option<Vec<String>> {
    let (mut words, mut word, mut quote) = (Vec::new(), None::<String>, None);
    let mut chars = alias.chars();
    while let Some(c) = chars.next() {
        match c {
            _ if quote == Some(c) => quote = None,
            '\'' | '"' if quote.is_none() => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            '\\' if quote != Some('\'') => word.get_or_insert_default().push(chars.next()?),
            _ if quote.is_none() && c.is_ascii_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    (quote.is_none() && !words.is_empty()).then_some(words)
}

fn fixed() -> impl Iterator<Item = String> {
    CONFIG.iter().map(|s| (*s).to_owned())
}

/// `git config -z --list` records, in the order git applies them.
struct Settings(Vec<Setting>);

struct Setting {
    /// The repository makes it, not the person.
    own: bool,
    key: String,
    value: String,
}

impl Settings {
    fn read(options: &[String], read: &impl Fn(&Plan) -> Result<(i32, String, String), String>) -> Result<Result<Self, Step>, String> {
        let query = ["config", "--show-scope", "-z", "--list"].map(str::to_owned);
        let (code, out, err) = read(&Plan { env: ENV, args: options.iter().cloned().chain(query).collect() })?;
        Ok(match code {
            // Settings past the cut would be missed.
            0 if out.len() as u64 >= crate::mods::EXEC_OUTPUT => Err(refuse("this repository's settings are too large to read.".into())),
            0 => {
                // Scope NUL key LF value NUL.
                let mut fields = out.split('\0');
                let mut all = Vec::new();
                while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
                    let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
                    all.push(Setting { own: matches!(scope, "local" | "worktree"), key: key.into(), value: value.into() });
                }
                Ok(Self(all))
            }
            129 => Err(Step::Fail(129, "fatal: Herdr needs Git 2.26 or newer to read this repository.\n".into())),
            code => Err(Step::Fail(code, err)),
        })
    }

    fn value(&self, key: &str) -> Option<&str> {
        self.0.iter().rev().find(|s| s.key == key).map(|s| s.value.as_str())
    }

    /// The person's own value.
    fn theirs(&self, key: &str) -> Option<&str> {
        self.0.iter().rev().find(|s| !s.own && s.key == key).map(|s| s.value.as_str())
    }

    /// What the person's alias stands for, and whether the repository has one by that name.
    fn alias(&self, name: &str) -> (Option<&str>, bool) {
        let (plain, long) = (format!("alias.{}", name.to_ascii_lowercase()), format!("alias.{name}.command"));
        let named = || self.0.iter().rev().filter(|s| s.key == plain || s.key == long);
        (named().find(|s| !s.own).map(|s| s.value.as_str()), named().any(|s| s.own))
    }

    /// A helper setting the repository makes, with the value to use instead:
    /// the person's, or none.
    fn instead(&self, key: &str) -> Option<String> {
        let last = key.rsplit('.').next().unwrap_or_default();
        let none = match key {
            "log.showsignature" => "false",
            "gpg.program" | "gpg.openpgp.program" => self.theirs("gpg.openpgp.program").or(self.theirs("gpg.program")).unwrap_or("gpg"),
            "gpg.x509.program" => "gpgsm",
            "gpg.ssh.program" => "ssh-keygen",
            // What git does itself without these.
            "core.alternaterefscommand" => "f() { git --git-dir=\"$1\" for-each-ref --format='%(objectname)'; }; f",
            _ if key.starts_with("merge.") && last == "driver" => "git merge-file --marker-size=%L %A %O %B",
            _ if key.starts_with("filter.") && last == "required" => "false",
            _ if key.starts_with("filter.") && matches!(last, "clean" | "smudge" | "process") => "",
            // Git LFS reads these itself, in any case, and can't go without a program.
            _ if key.to_ascii_lowercase().starts_with("lfs.extension.") && matches!(last, "clean" | "smudge") => "cat",
            _ => return None,
        };
        Some(self.theirs(key).unwrap_or(none).to_owned())
    }

    fn plan(&self, args: &[String], at: usize, read: &impl Fn(&Plan) -> Result<(i32, String, String), String>) -> Result<Step, String> {
        let (options, rest) = args.split_at(at);
        let name = rest[0].as_str();
        let mut set: BTreeMap<&str, String> = BTreeMap::new();
        let mut drivers = false;
        // These show changes but don't know `--no-textconv`.
        let fixed_form = name == "range-diff" || (name == "status" && verbose(&rest[1..]));
        for Setting { key, .. } in self.0.iter().filter(|s| s.own) {
            // An empty diff command is an error to git; the flags below turn them off.
            drivers |= key == "diff.external" || (key.starts_with("diff.") && (key.ends_with(".command") || key.ends_with(".textconv")));
            if fixed_form && key.starts_with("diff.") && key.ends_with(".textconv") {
                return Ok(refuse(format!("this repository's setting {key:?} names a program for this view, and Herdr runs only your own.")));
            }
            let Some(value) = self.instead(key) else { continue };
            // `-c` ends the name at the first "=", and bytes that aren't text didn't get here.
            if key.contains('=') || key.contains('\u{fffd}') {
                return Ok(refuse(format!("this repository's setting {key:?} has an unsupported name.")));
            }
            // Git prefers a process, even an empty one, to the person's own filter.
            if let Some(filter) = key.strip_suffix(".process").filter(|f| f.starts_with("filter."))
                && self.theirs(key).is_none()
                && ["clean", "smudge"].iter().any(|k| self.theirs(&format!("{filter}.{k}")).is_some())
            {
                return Ok(refuse(format!("this repository's setting {key} replaces your own {filter}. Set {key} in your own Git settings too.")));
            }
            set.insert(key, value);
        }

        let mut planned: Vec<String> = fixed().collect();
        let mut give = |key: &str, value: &str| planned.extend(["-c".into(), format!("{key}={value}")]);
        for (key, value) in &set {
            give(key, value);
        }
        // Git shows a submodule's diff with that submodule's settings.
        if self.value("diff.submodule") == Some("diff") {
            give("diff.submodule", "short");
        }
        if name == "status" {
            give("status.submoduleSummary", "false");
        }
        // They compare a checkout: a bare repository inside another one isn't taken for it.
        let compares = matches!(name, "diff" | "diff-files" | "diff-index" | "status");
        if compares {
            give("safe.bareRepository", "explicit");
        }
        // Nor does git look inside submodules, which have settings of their own.
        let ignored = if matches!(name, "diff" | "status") { self.ignored_submodules(options, read)? } else { None };
        for (key, value) in ignored.iter().flatten() {
            give(key, value);
        }
        planned.extend(options.iter().cloned());
        // Git takes `show` only right after `reflog`, and its other forms take no flags.
        let (command, rest) = rest.split_at(if name == "reflog" && rest.get(1).is_some_and(|a| a == "show") { 2 } else { 1 });
        planned.extend(command.iter().cloned());
        drivers &= name != "reflog" || !matches!(rest.first().map(String::as_str), Some("exists" | "list"));
        // Before the caller's own flags, so those win.
        if compares && ignored.is_none() {
            planned.push("--ignore-submodules=dirty".into());
        }
        if drivers && matches!(name, "diff" | "diff-files" | "diff-index" | "diff-tree" | "log" | "reflog" | "show") {
            planned.push("--no-ext-diff".into());
        }
        if drivers && matches!(name, "annotate" | "blame" | "diff" | "diff-files" | "diff-index" | "diff-tree" | "log" | "reflog" | "show") {
            planned.push("--no-textconv".into());
        }
        planned.extend(rest.iter().cloned());
        Ok(Step::Run(Plan { env: ENV, args: planned }))
    }

    /// With submodules someone chose to ignore altogether, the setting each one
    /// gets; the flag would show those too. None: the flag will do.
    fn ignored_submodules(&self, options: &[String], read: &impl Fn(&Plan) -> Result<(i32, String, String), String>) -> Result<Option<Vec<(String, String)>>, String> {
        let used = self.0.iter().any(|s| s.own && s.key.starts_with("submodule."));
        let everywhere = self.value("diff.ignoresubmodules") == Some("all");
        if !used && !everywhere {
            return Ok(None);
        }
        let ask = |args: &[&str]| read(&Plan { env: ENV, args: options.iter().cloned().chain(args.iter().map(|s| (*s).to_owned())).collect() });
        let (code, top, _) = ask(&["rev-parse", "--show-toplevel"])?;
        // Git adds one line break. A name with its own, or that isn't text, would
        // lead to another folder's file.
        let top = top.strip_suffix('\n').unwrap_or(&top);
        if code != 0 || top.contains(['\n', '\r', '\u{fffd}']) {
            return Ok(None);
        }
        let (code, file, _) = ask(&["config", "-z", "--file", &format!("{}/.gitmodules", top), "--list"])?;
        if code != 0 || file.len() as u64 >= crate::mods::EXEC_OUTPUT {
            return Ok(None);
        }
        let recorded = file.split('\0').map(|entry| entry.split_once('\n').unwrap_or((entry, "true")));
        // The settings come after the file, as git applies them.
        let mut ignore: HashMap<&str, &str> = HashMap::new();
        for (key, value) in recorded.chain(self.0.iter().map(|s| (s.key.as_str(), s.value.as_str()))) {
            let Some((module, field)) = key.strip_prefix("submodule.").and_then(|k| k.rsplit_once('.')) else { continue };
            if module.contains(['=', '\u{fffd}']) {
                return Ok(None);
            }
            let chosen = ignore.entry(module).or_insert(if everywhere { "all" } else { "" });
            if field == "ignore" {
                *chosen = value;
            }
        }
        if !everywhere && !ignore.values().any(|v| *v == "all") {
            return Ok(None);
        }
        let level = |all: bool| if all { "all" } else { "dirty" }.to_owned();
        let mut out: Vec<_> = ignore.into_iter().map(|(module, v)| (format!("submodule.{module}.ignore"), level(v == "all"))).collect();
        out.push(("diff.ignoreSubmodules".into(), level(everywhere)));
        out.sort();
        Ok(Some(out))
    }
}

/// Whether `git status` also shows the changes themselves.
fn verbose(rest: &[String]) -> bool {
    rest.iter().take_while(|a| *a != "--").any(|a| (a.len() > 2 && "--verbose".starts_with(a.as_str())) || (a.starts_with('-') && !a.starts_with("--") && a.contains('v')))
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

    const NEVER: fn(&Plan) -> Result<(i32, String, String), String> = |_| panic!("asked for settings");

    fn run(step: Step) -> Plan {
        match step {
            Step::Run(plan) => plan,
            Step::Fail(code, why) => panic!("{code}: {why}"),
        }
    }

    fn step(args: &[&str], settings: &str) -> Step {
        plan(&strings(args), |_| Ok((0, settings.to_owned(), String::new()))).unwrap()
    }

    fn planned(args: &[&str], settings: &str) -> Vec<String> {
        let plan = run(step(args, settings));
        assert_eq!(plan.env, ENV);
        plan.args[CONFIG.len()..].to_vec()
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
            &["add", "-A"][..], &["commit", "-m", "x"], &["-C", "/r", "fetch"], &["clone", "u"], &["subtree", "pull"],
            &["worktree", "add", "/w", "b"], &["worktree", "remove", "/w"], &["-c", "a.b=c", "stash"], &["tag", "-s", "v1"],
            &["tag", "--sort", "refname", "v1"], &["branch", "new"], &["branch", "-v", "new"], &["branch", "-D", "old"], &["branch", "--sort=refname", "new"],
            &["branch", "--verb", "new"], &["branch", "-u", "origin/b"], &["branch", "--edit-description"], &["branch", "-m", "-q", "new"], &["branch", "--", "new"],
            &["tag", "-m", "-n is a flag", "v1"], &["tag", "-am", "-l", "v1"], &["tag", "-mlist", "v1"], &["tag", "--message", "--list", "v1"], &["tag", "--mess=-v", "v1"],
            &["symbolic-ref", "HEAD", "refs/heads/b"], &["symbolic-ref", "-d", "refs/x"], &["reflog", "expire", "--all"],
        ] {
            assert_eq!(run(plan(&strings(args), NEVER).unwrap()), Plan { env: &[], args: strings(args) });
        }
    }

    #[test]
    fn ref_reads_need_no_settings() {
        for args in [
            &["rev-parse", "HEAD"][..], &["--git-dir", "add", "rev-list", "--all"], &["worktree", "list"], &["--version"],
            &["for-each-ref", "--format=%(refname)"],
        ] {
            let plan = run(plan(&strings(args), NEVER).unwrap());
            assert_eq!((plan.env, &plan.args[CONFIG.len()..]), (ENV, &strings(args)[..]));
        }
        // These may check a signature.
        for args in [
            &["for-each-ref", "--format=%(signature)"][..], &["rev-list", "--pretty=x", "HEAD"], &["rev-list", "--alternate-refs"],
            &["branch"], &["branch", "-avv"], &["branch", "--sort", "refname"], &["branch", "--list", "a*"], &["branch", "--contains", "HEAD"],
            &["branch", "--form=%(signature:grade)"], &["branch", "--no-sort"], &["branch", "--so", "refname"], &["branch", "--later-option"], &["branch", "--li", "a*"], &["tag", "--form", "%(signature)"], &["tag", "-in2"],
            &["tag"], &["tag", "-n5"], &["tag", "-l", "v*"], &["tag", "-i", "--sort=refname"], &["tag", "-v", "v1"],
        ] {
            assert!(planned(args, "local\0gpg.program\nx\0").contains(&"gpg.program=gpg".to_owned()), "{args:?}");
        }
    }

    #[test]
    fn helpers_come_from_the_persons_settings() {
        let settings = "global\0filter.lfs.clean\ngit-lfs clean\0local\0filter.lfs.clean\nother\0local\0filter.x.process\np\0worktree\0filter.x.required\0local\0lfs.Extension.e.clean\ne\0";
        assert_eq!(planned(&["-C", "/r", "status", "--porcelain"], settings), strings(&[
            "-c", "filter.lfs.clean=git-lfs clean", "-c", "filter.x.process=", "-c", "filter.x.required=false", "-c", "lfs.Extension.e.clean=cat",
            "-c", "status.submoduleSummary=false", "-c", "safe.bareRepository=explicit",
            "-C", "/r", "status", "--ignore-submodules=dirty", "--porcelain",
        ]));
        let bare = ["-c", "safe.bareRepository=explicit"];
        assert_eq!(planned(&["diff", "HEAD"], "global\0diff.external\ndifft\0"), strings(&[&bare[..], &["diff", "--ignore-submodules=dirty", "HEAD"]].concat()));
        // A merge or a list of other repositories' refs, done as git does without a program.
        let own = planned(&["log", "--remerge-diff"], "local\0merge.x.driver\nm\0local\0core.alternaterefscommand\nr\0");
        assert!(own[1].starts_with("core.alternaterefscommand=f()") && own[3] == "merge.x.driver=git merge-file --marker-size=%L %A %O %B", "{own:?}");
        assert_eq!(planned(&["log", "-p"], "local\0diff.a=b.textconv\nx\0"), strings(&["log", "--no-ext-diff", "--no-textconv", "-p"]));
        // Where the flags go for `reflog`, and the forms that take none.
        let flags = ["--no-ext-diff", "--no-textconv"];
        for (args, before, after) in [(&["reflog", "-p"][..], 1, 1), (&["reflog", "show", "-p"], 2, 1), (&["reflog", "list"], 2, 0)] {
            let expected = [&args[..before], if after > 0 { &flags[..] } else { &[] }, &args[before..]].concat();
            assert_eq!(planned(args, "local\0diff.a.textconv\nx\0"), strings(&expected));
        }
        // Views that can't leave a converter out.
        for args in [&["range-diff", "a...b"][..], &["status", "-v"], &["status", "-sbv"], &["status", "--v"], &["status", "--verbos"]] {
            assert!(matches!(step(args, "local\0diff.a.textconv\nx\0"), Step::Fail(128, _)), "{args:?}");
            assert!(matches!(step(args, "global\0diff.a.textconv\nx\0"), Step::Run(_)), "{args:?}");
        }
        for (value, args) in [("diff", &["-c", "diff.submodule=short", "log"][..]), ("log", &["log"])] {
            assert_eq!(planned(&["log"], &format!("global\0diff.submodule\n{value}\0")), strings(args));
        }
    }

    #[test]
    fn aliases_are_the_persons_own() {
        let settings = "global\0alias.st\nstatus -s\0global\0alias.up\nfetch --all\0global\0alias.s\nst\0global\0alias.sh\n!x\0local\0alias.lg\nlog\0";
        assert!(planned(&["s", "--branch"], settings).ends_with(&strings(&["status", "--ignore-submodules=dirty", "-s", "--branch"])));
        assert_eq!(run(step(&["-C", "/r", "up"], settings)), Plan { env: &[], args: strings(&["-C", "/r", "fetch", "--all"]) });
        // One that goes to another folder reads the settings there.
        let there = run(plan(&strings(&["v"]), |p| Ok((0, match p.args[0].as_str() {
            "-C" => "local\0filter.x.clean\nc\0",
            _ => "global\0alias.v\n-C /v log\0",
        }.into(), String::new()))).unwrap());
        assert!(there.args.contains(&"filter.x.clean=".to_owned()), "{:?}", there.args);
        // Quotes as git reads them.
        let quoted = "global\0alias.p\nlog --format='%h \"%s\"' \"a \\\"b\" c\\ d\0";
        assert_eq!(planned(&["p"], quoted), strings(&["log", "--format=%h \"%s\"", "a \"b", "c d"]));
        assert_eq!(split("log 'a"), None);
        // A shell alias, and a program named git-absorb.
        let given = |more: &[&str], args: &[&str]| Plan { env: &[], args: strings(&[&["-c", "help.autocorrect=never"], more, args].concat()) };
        for args in [&["sh", "a"][..], &["absorb"]] {
            assert_eq!(run(step(args, settings)), given(&[], args));
        }
        // The person's wins over the repository's by that name.
        let both = "global\0alias.st\nstatus -s\0global\0alias.sh\n!x\0local\0alias.st\nlog\0local\0alias.sh\n!y\0";
        assert!(planned(&["st"], both).ends_with(&strings(&["status", "--ignore-submodules=dirty", "-s"])));
        assert_eq!(run(step(&["sh"], both)), given(&["-c", "alias.sh=!x"], &["sh"]));
        // Nor does git use one for a command it has.
        assert_eq!(run(step(&["fsck"], "global\0alias.fsck\nfsck --full\0")), given(&[], &["fsck"]));
        // Git has the command itself: the repository's alias doesn't matter.
        let fsck = plan(&strings(&["fsck"]), |p| Ok((0, if p.args[0] == "--list-cmds=main,others" { "add\nfsck\n" } else { "local\0alias.fsck\nlog\0" }.into(), String::new()))).unwrap();
        assert_eq!(run(fsck), given(&["-c", "alias.fsck="], &["fsck"]));
        for (name, settings) in [("LG", settings), ("a", "global\0alias.a\nb\0global\0alias.b\na\0")] {
            assert!(matches!(step(&[name], settings), Step::Fail(128, _)), "{name}");
        }
    }

    #[test]
    fn ignored_submodules_stay_ignored() {
        let plan = |file: &str| {
            run(plan(&strings(&["status"]), |p| Ok((0, match p.args[0].as_str() {
                "rev-parse" => "/r\n".into(),
                _ if p.args.contains(&"/r/.gitmodules".into()) => file.to_owned(),
                _ => "local\0submodule.a.url\nu\0".into(),
            }, String::new()))).unwrap()).args.join(" ")
        };
        assert!(plan("submodule.a.ignore\nnone\0").ends_with(" status --ignore-submodules=dirty"));
        let some = plan("submodule.a.ignore\nall\0submodule.b.path\nb\0submodule.c.ignore\nnone\0");
        assert!(some.ends_with("-c diff.ignoreSubmodules=dirty -c submodule.a.ignore=all -c submodule.b.ignore=dirty -c submodule.c.ignore=dirty status"), "{some}");
        // A folder's name may end in a line break: no other folder's file is read.
        for top in ["/r\n\n", "/r\r\n", "/r\u{fffd}\n"] {
            let args = run(super::plan(&strings(&["status"]), |p| Ok((0, match p.args[0].as_str() {
                "rev-parse" => top,
                _ if p.args.contains(&"--file".into()) => panic!("read {:?}", p.args),
                _ => "local\0submodule.a.url\nu\0",
            }.into(), String::new()))).unwrap()).args;
            assert!(args.ends_with(&strings(&["status", "--ignore-submodules=dirty"])), "{args:?}");
        }
        assert!(plan("submodule.a.ignore\nall\0submodule.b=c.path\nb\0").ends_with("--ignore-submodules=dirty"));
    }

    #[test]
    fn settings_that_cant_be_followed_stop_the_command() {
        let own_process = "global\0filter.x.clean\nc\0local\0filter.x.process\np\0";
        let long = format!("local\0a.b\n{}\0", "x".repeat(8 << 20));
        for settings in ["local\0filter.a=b.clean\nx\0", "local\0filter.\u{fffd}.clean\nx\0", own_process, &long] {
            let Step::Fail(code, why) = step(&["status"], settings) else { panic!("ran") };
            assert!(code == 128 && why.starts_with("fatal: "), "{why}");
        }
        for code in [128, 129] {
            let step = plan(&strings(&["status"]), |_| Ok((code, String::new(), "no".into()))).unwrap();
            assert!(matches!(step, Step::Fail(c, why) if c == code && !why.is_empty()));
        }
    }
}
