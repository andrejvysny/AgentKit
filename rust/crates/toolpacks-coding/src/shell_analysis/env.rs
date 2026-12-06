//! Environment variables that change what `bash -c` or `git` run before or
//! instead of the analysed command. If the command's environment holds one,
//! no command is proven.

use std::collections::HashMap;

const EXACT: &[&str] = &[
    // Sourced by a non-interactive bash before the command.
    "BASH_ENV",
    "ENV",
    // Change globbing and shell options of the child shell.
    "GLOBIGNORE",
    "SHELLOPTS",
    "BASHOPTS",
    // Redirects `cd` (the sandbox env drops it; checked again here).
    "CDPATH",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_EXEC_PATH",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

/// `BASH_FUNC_x%%` is an exported function that shadows the command `x`.
const PREFIXES: &[&str] = &["BASH_FUNC_", "GIT_CONFIG", "GIT_TRACE"];

/// The first variable that blocks every proof, if any. An empty value of an
/// exact name is inert; a prefix match blocks whatever its value.
pub(super) fn blocking_variable(env: &HashMap<String, String>) -> Option<String> {
    let mut found: Vec<&String> = env
        .iter()
        .filter(|(name, value)| {
            PREFIXES.iter().any(|p| name.starts_with(p))
                || (EXACT.contains(&name.as_str()) && !value.is_empty())
        })
        .map(|(name, _)| name)
        .collect();
    found.sort();
    found.first().map(|name| (*name).clone())
}
