# Third-party material in this directory

`moby-default-v0.3.0.json` is `seccomp/default.json` from
<https://github.com/moby/profiles>, tag `seccomp/v0.3.0`, commit
`4b8214fc4971e06172938a1f1554ccff6647ee80`, unmodified, by the Moby
project authors (the upstream LICENSE carries no separate copyright line).
It is licensed under the Apache License, Version 2.0; the full text is in
`LICENSE-moby-profiles.txt`. The upstream repository has no NOTICE file at
that commit.

`profile.json` is derived from it. The changes are removals only and are
listed in `../seccomp.rs`. It is distributed under the same Apache License,
Version 2.0. The rest of this crate is under the repository's MIT licence.
