# clins-packages

Part of [clins-rs](https://github.com/genshiai/clins-rs), an experimental offline FHIR R4 / JP-CLINS validator. See the repository README for usage, coverage and license attribution.

## What the lock pins

A provider may rebuild a package without changing its version. The order and times inside the tgz
and the build time in `package/package.json` then differ, even if every definition is the same.
So `prepare` and every load compare what is in a package with `clins-packages.lock.json`, not the
bytes of the archive around it:

| Checked | Against |
|---|---|
| Every file of a package except `package/package.json` | `contents_sha256`. A changed byte, or an added, removed or renamed file, stops |
| `package/package.json` | The fields the validator relies on: name, version, FHIR version and dependencies |
| Official examples (`fixtures`) | `sha256` of the file itself |

`contents_sha256` is the SHA-256 of one line per file, sorted by the bytes of the path: the file's
own SHA-256, two spaces, the path, a line feed. To compute it by hand, unpack the tgz into an empty
directory and run there:

```sh
find . -type f ! -path ./package/package.json -print0 | LC_ALL=C sort -z |
  xargs -0 shasum -a 256 | sed 's|  \./|  |' | shasum -a 256
```

## When it stops

The error names the package, the expected value and the actual one. A mere rebuild does not stop,
so at least one file is different:

1. Unpack the file you had (`prepare` never overwrites one) and the one now at `source` into two
   empty directories, and read `diff -r`.
2. Decide whether to accept the change: does it match what the provider announced, and which
   validation results change?
3. To accept it, put the actual value in the lock, run `scripts/check.sh`, and record the
   comparison in the commit message.
