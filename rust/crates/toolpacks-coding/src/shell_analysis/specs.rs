//! Option tables of the generic rules: which options each command may take.
//! An option that is not listed is refused.

use super::rules::{Lead, NONE, Spec};

const GREP_UNLESS: &[&str] = &["-e", "-f", "--regexp", "--file"];

const GREP: Spec = Spec {
    short_flags: "aEFGHhIiLlnoPqsTUuVvwxzZ",
    short_value: "ABCDem",
    short_path: "f",
    long_flags: &[
        "--text",
        "--extended-regexp",
        "--fixed-strings",
        "--basic-regexp",
        "--perl-regexp",
        "--with-filename",
        "--no-filename",
        "--ignore-case",
        "--no-ignore-case",
        "--files-with-matches",
        "--files-without-match",
        "--count",
        "--only-matching",
        "--quiet",
        "--silent",
        "--no-messages",
        "--invert-match",
        "--word-regexp",
        "--line-regexp",
        "--line-number",
        "--byte-offset",
        "--null",
        "--null-data",
        "--initial-tab",
    ],
    long_value: &[
        "--regexp",
        "--max-count",
        "--after-context",
        "--before-context",
        "--context",
        "--include",
        "--exclude",
        "--exclude-dir",
        "--label",
        "--binary-files",
        "--devices",
    ],
    long_path: &["--file", "--exclude-from"],
    long_opt: &["--color", "--colour"],
    lead: Lead::Pattern(GREP_UNLESS),
    digits: true,
    implicit_cwd: true,
    ..NONE
};

const RG: Spec = Spec {
    short_flags: "acFHhIilnNopPqsSvVwxU",
    // No `-g`/`--glob`/`--iglob`/`-t`/`--type`/`--ignore-file`: an override
    // glob, a type or an ignore-file `!` rule also matches hidden files
    // (`.git/config`), which rg otherwise skips.
    short_value: "ABCmejMEdr",
    short_path: "f",
    long_flags: &[
        "--files",
        "--files-with-matches",
        "--files-without-match",
        "--count",
        "--count-matches",
        "--line-number",
        "--no-line-number",
        "--ignore-case",
        "--smart-case",
        "--case-sensitive",
        "--fixed-strings",
        "--word-regexp",
        "--line-regexp",
        "--invert-match",
        "--heading",
        "--no-heading",
        "--with-filename",
        "--no-filename",
        "--json",
        "--stats",
        "--only-matching",
        "--no-messages",
        "--multiline",
        "--pcre2",
        "--column",
        "--vimgrep",
        "--type-list",
        "--quiet",
        "--null",
        "--text",
        "--no-config",
        "--trim",
        "--sort-files",
        "--no-ignore",
    ],
    long_value: &[
        "--regexp",
        "--max-count",
        "--context",
        "--before-context",
        "--after-context",
        "--max-depth",
        "--sort",
        "--sortr",
        "--max-columns",
        "--replace",
        "--threads",
        "--encoding",
        // rg takes the next word as the colour (`--color never`).
        "--color",
    ],
    long_path: &["--file"],
    lead: Lead::Pattern(&["-e", "-f", "--regexp", "--file", "--files", "--type-list"]),
    implicit_cwd: true,
    ..NONE
};

const CAT: Spec = Spec {
    short_flags: "AbeEnstTuv",
    long_flags: &[
        "--number",
        "--number-nonblank",
        "--show-all",
        "--show-ends",
        "--show-tabs",
        "--show-nonprinting",
        "--squeeze-blank",
    ],
    ..NONE
};

const HEAD: Spec = Spec {
    short_flags: "qvz",
    short_value: "nc",
    long_flags: &["--quiet", "--silent", "--verbose", "--zero-terminated"],
    long_value: &["--lines", "--bytes"],
    digits: true,
    ..NONE
};

const WC: Spec = Spec {
    short_flags: "lwcmL",
    long_flags: &[
        "--lines",
        "--words",
        "--bytes",
        "--chars",
        "--max-line-length",
    ],
    ..NONE
};

const LS: Spec = Spec {
    short_flags: "1aAbBcCdfFgGhHiklmnopqrRsStuUvxXZ",
    long_flags: &[
        "--all",
        "--almost-all",
        "--directory",
        "--classify",
        "--recursive",
        "--reverse",
        "--size",
        "--inode",
        "--human-readable",
        "--si",
        "--numeric-uid-gid",
        "--literal",
        "--group-directories-first",
    ],
    long_opt: &["--color", "--time-style"],
    implicit_cwd: true,
    ..NONE
};

const TREE: Spec = Spec {
    short_flags: "aCdfFghiJnpqrsuvDxNSA",
    short_value: "LPI",
    long_flags: &[
        "--noreport",
        "--dirsfirst",
        "--gitignore",
        "--prune",
        "--du",
        "--charset-ascii",
    ],
    long_value: &["--filelimit", "--charset"],
    implicit_cwd: true,
    ..NONE
};

const DU: Spec = Spec {
    short_flags: "ahkmcsxHPbSg",
    short_value: "dBt",
    long_flags: &[
        "--human-readable",
        "--summarize",
        "--total",
        "--apparent-size",
        "--si",
        "--all",
        "--one-file-system",
    ],
    long_value: &["--max-depth", "--block-size", "--threshold", "--exclude"],
    implicit_cwd: true,
    ..NONE
};

/// `-N`/`--new-file` is not listed: with a directory it reads files that
/// exist on one side only. Directory operands are refused (`files_only`).
const DIFF: Spec = Spec {
    short_flags: "qsuycBbiwEpaTtZe",
    short_value: "UCxIL",
    short_path: "X",
    long_flags: &[
        "--brief",
        "--ignore-all-space",
        "--ignore-space-change",
        "--ignore-case",
        "--report-identical-files",
        "--side-by-side",
        "--text",
        "--minimal",
        "--show-c-function",
        "--strip-trailing-cr",
        "--normal",
    ],
    long_opt: &["--unified", "--context", "--color"],
    long_path: &["--exclude-from"],
    long_value: &["--exclude"],
    files_only: true,
    ..NONE
};

pub(super) fn spec_for(name: &str) -> Option<Spec> {
    Some(match name {
        "cat" => CAT,
        "head" | "tail" => HEAD,
        "wc" => WC,
        "ls" => LS,
        "tree" => TREE,
        "du" => DU,
        "diff" => DIFF,
        "grep" | "egrep" | "fgrep" => GREP,
        "rg" => RG,
        "nl" => Spec {
            short_flags: "p",
            short_value: "bfhilnsvwd",
            ..NONE
        },
        // No `-f`: its names come from a file or stdin, unseen here.
        "file" => Spec {
            short_flags: "bhiLnN",
            long_flags: &["--brief", "--mime", "--mime-type", "--mime-encoding"],
            ..NONE
        },
        "stat" => Spec {
            short_flags: "Lx",
            short_value: "c",
            long_flags: &["--dereference", "--terse"],
            long_value: &["--format", "--printf"],
            ..NONE
        },
        "basename" => Spec {
            short_flags: "az",
            short_value: "s",
            ..NONE
        },
        "dirname" => Spec {
            short_flags: "z",
            ..NONE
        },
        "realpath" => Spec {
            short_flags: "eEmqszLP",
            long_flags: &[
                "--canonicalize-existing",
                "--canonicalize-missing",
                "--no-symlinks",
                "--quiet",
                "--strip",
                "--zero",
                "--logical",
                "--physical",
            ],
            long_path: &["--relative-to", "--relative-base"],
            ..NONE
        },
        "readlink" => Spec {
            short_flags: "fenmqsvz",
            long_flags: &[
                "--canonicalize",
                "--canonicalize-existing",
                "--canonicalize-missing",
                "--no-newline",
                "--quiet",
                "--silent",
                "--verbose",
                "--zero",
            ],
            ..NONE
        },
        "cmp" => Spec {
            short_flags: "bls",
            short_value: "ni",
            long_flags: &["--print-bytes", "--verbose", "--quiet", "--silent"],
            long_value: &["--ignore-initial", "--bytes"],
            ..NONE
        },
        "comm" => Spec {
            short_flags: "123z",
            long_flags: &[
                "--check-order",
                "--nocheck-order",
                "--total",
                "--zero-terminated",
            ],
            long_opt: &["--output-delimiter"],
            ..NONE
        },
        "sort" => Spec {
            short_flags: "bdfgiMhnRrsuVzcCm",
            short_value: "ktS",
            long_flags: &[
                "--reverse",
                "--numeric-sort",
                "--unique",
                "--ignore-case",
                "--human-numeric-sort",
                "--version-sort",
                "--stable",
                "--ignore-leading-blanks",
                "--dictionary-order",
                "--general-numeric-sort",
                "--month-sort",
                "--random-sort",
                "--check",
                "--merge",
                "--zero-terminated",
            ],
            long_value: &["--key", "--field-separator", "--buffer-size", "--parallel"],
            ..NONE
        },
        "uniq" => Spec {
            short_flags: "cdDiuz",
            short_value: "fsw",
            long_flags: &[
                "--count",
                "--repeated",
                "--ignore-case",
                "--unique",
                "--zero-terminated",
            ],
            long_value: &["--skip-fields", "--skip-chars", "--check-chars"],
            max_positional: Some(1),
            ..NONE
        },
        "cut" => Spec {
            short_flags: "nsz",
            short_value: "bcdf",
            long_flags: &["--complement", "--only-delimited", "--zero-terminated"],
            long_opt: &["--output-delimiter"],
            long_value: &["--bytes", "--characters", "--delimiter", "--fields"],
            ..NONE
        },
        "tr" => Spec {
            short_flags: "cCdsut",
            lead: Lead::Literal,
            max_positional: Some(2),
            ..NONE
        },
        "pwd" => Spec {
            short_flags: "LP",
            lead: Lead::Literal,
            ..NONE
        },
        "which" => Spec {
            short_flags: "as",
            lead: Lead::Literal,
            ..NONE
        },
        _ => return None,
    })
}

pub(super) const SED: Spec = Spec {
    short_flags: "nEr",
    short_value: "e",
    ..NONE
};

pub(super) const JQ: Spec = Spec {
    short_flags: "cCrasSenjMR",
    short_path: "fL",
    long_flags: &[
        "--compact-output",
        "--raw-output",
        "--null-input",
        "--slurp",
        "--sort-keys",
        "--exit-status",
        "--raw-input",
        "--tab",
        "--ascii-output",
        "--join-output",
        "--monochrome-output",
        "--color-output",
    ],
    long_value: &["--indent"],
    long_path: &["--from-file"],
    long_pair_value: &["--arg", "--argjson"],
    long_pair_path: &["--slurpfile", "--rawfile"],
    ..NONE
};
