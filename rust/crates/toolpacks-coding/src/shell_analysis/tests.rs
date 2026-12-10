use std::collections::HashMap;
use std::path::Path;

use super::{AnalysisContext, ShellVerdict, analyze};

fn run(command: &str) -> super::ShellAnalysis {
    let env = HashMap::new();
    analyze(
        command,
        &AnalysisContext {
            root: Path::new("/w/root"),
            cwd: Path::new("/w/root"),
            env: &env,
            secret_denies: true,
        },
    )
}

fn proven(command: &str) -> bool {
    run(command).verdict == ShellVerdict::ProvenReadOnly
}

#[test]
fn read_only_commands_are_proven() {
    for command in [
        "cat README.md",
        "rg --no-ignore foo src | head -20",
        "cd src && cat a.rs",
        "grep -n needle src/lib.rs 2>/dev/null",
        "find . -name '*.rs' -type f",
        "sed -n '1,40p' src/lib.rs",
        "wc -l src/*.rs",
        "cat a | sort | uniq -c",
        "/bin/cat a",
        "! grep -q x a",
        "cat a 2>&1 >/dev/null",
        "cat < a",
        "echo hello 'two words'",
        "jq .name package.json",
        "cat a;\ncat b",
        "sed -n -e 5p -e '/x/p' a",
        "find src -newer a -print",
        "cd src; cat a",
    ] {
        let analysis = run(command);
        assert_eq!(
            analysis.verdict,
            ShellVerdict::ProvenReadOnly,
            "{command}: {:?}",
            analysis.reason
        );
        assert!(analysis.reason.is_none(), "{command}");
    }
}

#[test]
fn everything_else_is_not_proven() {
    for command in [
        "cat /etc/passwd",
        "grep -rn needle .",
        "grep -R needle .",
        "grep --recursive needle .",
        "grep -d recurse needle .",
        "diff -r a b",
        "cat ../x",
        "echo hi > f",
        "FOO=1 cat a",
        "cat $(ls)",
        "cat `ls`",
        "find . -delete",
        "find . -exec rm {} \\;",
        "sed -i s/a/b/ f",
        "sed 's/a/b/w out' f",
        "sort -o out a",
        "uniq a b",
        "cat .env",
        "tail -f log",
        "(cat a)",
        "cat a &",
        "cat <<EOF\nx\nEOF",
        "cat <<< hi",
        "rg --no-ignore --pre x foo",
        "ls ~",
        "cat a; rm b",
        "cd /tmp && ls",
        "cat \"$HOME/x\"",
        "ls {a,b}",
        "python3 -c 'print(1)'",
        "cat 'unterminated",
        "cat a >> /dev/null",
        "cat a > /dev/nullx",
        "cat <(ls)",
        "cat $((1+2))",
        "time cat a",
        "if true; then cat a; fi",
        "{ cat a; }",
        "f() { cat a; }",
        "for i in a; do cat $i; done",
        "cd",
        "cd -",
        "cat *",
        "cat .e*",
        "cat .git/config",
        "cat *.pem",
        "grep -R x .",
        "rg --no-ignore -u foo",
        "rg --no-ignore --hidden foo",
        "rg --no-ignore -L foo",
        "rg --no-ignore -z foo",
        "find -L .",
        "jq -n env",
        "jq -n '$ENV'",
        "jq -f prog.jq a",
        "sed -n '1p;2p' a",
        "sed -n '1,3{p;d}' a",
        "sed -s -n 1p a",
        "head -f a",
        "echo $PATH",
        "echo a*",
        "grep a* file",
        "ls -z",
        "env",
        "cat a || rm b",
        "echo hi | tee out",
        "true && xargs rm",
        "cd a ; cat ../../x",
        "cd a || cat ../../x",
    ] {
        let analysis = run(command);
        assert_eq!(
            analysis.verdict,
            ShellVerdict::NotProven,
            "{command} should not be proven"
        );
        assert!(analysis.reason.is_some(), "{command}");
    }
}

#[test]
fn reasons_have_stable_prefixes() {
    for (command, prefix) in [
        ("rm x", "unknown_command: rm"),
        ("cat $(ls)", "syntax: expansion"),
        ("cat `ls`", "syntax: command_substitution"),
        ("cat /etc/passwd", "path_outside_root: /etc/passwd"),
        ("cat .env", "sensitive_path: .env"),
        ("cat 'x", "parse_error"),
        ("echo hi > f", "redirect: "),
        ("FOO=1 cat a", "syntax: assignment"),
        ("(cat a)", "syntax: compound_command"),
        ("cat a &", "syntax: background"),
        ("git push", "unknown_git_subcommand: push"),
        ("cat a \\\n; rm b", "syntax: line_continuation"),
    ] {
        let reason = run(command).reason.unwrap_or_default();
        assert!(reason.starts_with(prefix), "{command}: {reason}");
    }
}

#[test]
fn analysis_lists_commands_and_reads() {
    let analysis = run("cd src && cat a.rs | wc -l");
    assert_eq!(analysis.commands, ["cd", "cat", "wc"]);
    assert!(
        analysis
            .reads
            .contains(&Path::new("/w/root/src/a.rs").to_path_buf())
    );
}

#[test]
fn cd_that_may_fail_does_not_widen_later_paths() {
    // If `cd a` fails the shell stays in the root, where `../../x` leaves it.
    assert!(!proven("cd a; cat ../../x"));
    assert!(!proven("cd a || cat ../../x"));
    // Only the right side of `&&` is known to run inside the new directory.
    assert!(proven("cd a/b && cat ../c"));
    assert!(!proven("cd a/b; cat ../c ../../../x"));
    // Pipeline stages run in subshells; their `cd` does not persist.
    assert!(!proven("cd a | cat; cat ../../x"));
}

#[test]
fn working_directory_must_stay_inside_the_root() {
    let env = HashMap::new();
    let ctx = |cwd: &'static str| AnalysisContext {
        root: Path::new("/w/root"),
        cwd: Path::new(cwd),
        env: &env,
        secret_denies: true,
    };
    assert!(analyze("ls", &ctx("/w/root/src")).verdict == ShellVerdict::ProvenReadOnly);
    assert!(analyze("ls", &ctx("/w")).verdict == ShellVerdict::NotProven);
    assert!(analyze("ls", &ctx("/w/root/../x")).verdict == ShellVerdict::NotProven);
    let relative_root = AnalysisContext {
        root: Path::new("w/root"),
        cwd: Path::new("w/root"),
        env: &env,
        secret_denies: true,
    };
    assert!(analyze("ls", &relative_root).verdict == ShellVerdict::NotProven);
}

#[cfg(unix)]
#[test]
fn a_symlink_cannot_lead_out_of_the_root() {
    let base =
        std::env::temp_dir().join(format!("agentkit-shell-analysis-{}", uuid::Uuid::new_v4()));
    let root = base.join("root");
    let outside = base.join("outside");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret"), "x").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    std::os::unix::fs::symlink(root.join("sub"), root.join("inside")).unwrap();
    let env = HashMap::new();
    let ctx = AnalysisContext {
        root: &root,
        cwd: &root,
        env: &env,
        secret_denies: true,
    };
    let verdict = |command: &str| analyze(command, &ctx).verdict == ShellVerdict::ProvenReadOnly;
    assert!(!verdict("cat link/secret"));
    assert!(!verdict("cd link && cat secret"));
    assert!(!verdict("cat link/../root/sub/x"));
    assert!(!verdict("cat inside/../x"));
    assert!(verdict("cat inside/x"));
    assert!(verdict("cat sub/x"));
    std::fs::remove_dir_all(&base).unwrap();
}

/// Without a sandbox that denies sensitive names inside the root (the
/// Linux sandbox), a command that walks a folder could read or list a
/// `.env`, so it is not proven; a command whose every path is checked here
/// still is.
#[test]
fn folder_walkers_need_a_sandbox_that_denies_secrets() {
    let env = HashMap::new();
    let ctx = |secret_denies| AnalysisContext {
        root: Path::new("/w/root"),
        cwd: Path::new("/w/root"),
        env: &env,
        secret_denies,
    };
    let proven = |command: &str, secret_denies: bool| {
        analyze(command, &ctx(secret_denies)).verdict == ShellVerdict::ProvenReadOnly
    };
    for walker in [
        "rg --no-ignore needle",
        "find . -name x",
        "tree",
        "du -sh",
        "ls -R",
        "ls -laR src",
        "ls --recursive",
        "cat a && find .",
    ] {
        assert!(proven(walker, true), "{walker} is proven under Seatbelt");
        assert!(!proven(walker, false), "{walker} must not be proven");
        assert!(
            analyze(walker, &ctx(false))
                .reason
                .is_some_and(|reason| reason.starts_with("needs_secret_denies:")),
            "{walker}"
        );
    }
    for explicit in [
        "cat README.md",
        "cd src && cat a.rs",
        "grep -n x README.md 2>/dev/null",
        "ls",
        "ls -la src",
        "wc -l a.rs b.rs",
        "head -n 5 a.rs",
    ] {
        assert!(proven(explicit, false), "{explicit} stays proven");
    }
}
