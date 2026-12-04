---
layout: default
keywords:
comments: false

title: Trust
description: How shadowenv manages authorization

page_nav:
  prev:
    content: Best Practices
    url: /best-practices
  next:
    content: Integration
    url: /integration
---

**Short version: Run `shadowenv trust` to tell Shadowenv that it's ok to run from the closest shadowenv directory.**

Because of how shadowenv works (loading code from directories as you `cd` into them), it's important to have some concept of trusting shadowlisp code before it's allowed to run. Shadowenv does this by marking directories as trusted, allowing any code within them to be run. The main case we're trying to defend against is downloading a random tarball and having it modify your environment upon `cd`'ing into it.

The first time Shadowenv runs, it will create a secret key at `~/.config/shadowenv/trust-key-v3`. When you `cd` into a directory with a `.shadowenv.d` (or create one), you'll see an error message if any of the shadowenv directories in the path are untrusted:

```
shadowenv failure: The following directories contain untrusted shadowenv programs (see shadowenv help trust to learn more):
/path/to/env/a/b/.shadowenv.d
/path/to/env/a/.shadowenv.d
```

If you run `shadowenv trust`, a new file will be created at `.shadowenv.d/.trust-v3-<fingerprint>`, where `<fingerprint>` is derived from your key. The contents of the file is a keyed BLAKE3 authentication tag of the directory in which the `.shadowenv.d` lives. Before loading any code, shadowenv verifies this tag.

This tag will become invalid if you move the directory, and shadowenv resolves symbolic links before computing it.

During migration from older versions of shadowenv, existing `.shadowenv.d/.trust-<fingerprint>` Ed25519 signatures verified against `~/.config/shadowenv/trust-key-v2` are still accepted and automatically upgraded to `.trust-v3-<fingerprint>`. To revoke trust for a migrated directory while both formats are supported, remove both `.trust-v3-*` and `.trust-*` (or rotate/remove both `trust-key-v3` and `trust-key-v2`).

## Multiple Shadowenvs in the file path

Shadowenv loads envs from all ancestors of the current directory. The loading is an all-or-nothing approach:

- If all envs that lead up to the current directory are trusted, then shadowenv will load everything.
- If not, then nothing will be loaded.

Shadowenv will let you know which environments are untrusted in the path:

```
shadowenv failure: The following directories contain untrusted shadowenv programs (see shadowenv help trust to learn more):
/path/to/env/a/b/.shadowenv.d
/path/to/env/a/.shadowenv.d
```

Note that Shadowenv applies envs from higher up the file system tree first.
