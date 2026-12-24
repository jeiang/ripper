# rip in Blood

A proof of concept: all of `rip`, ported from Rust to [Blood](https://blood-lang.org) 0.0.21 to see how fast, small and testable that makes it.
Commands, trash on disk and guarantees are those of `docs/design.md`. The Rust crate in `src/` is still what this repository packages and releases.

## Build and test

In the devshell, on Linux:

- `just blood-build` makes `blood/.blood/rip`, a static binary.
- `just blood-test` runs the linter and the port's own tests, and then the sandbox tests in `tests/` on that binary.
- `blood/bench.sh BIN...` times builds of rip side by side.

Blood cannot include a file in a program. So `src/completions.blood` is a copy of `completions/`, which `just blood-build` renews.

## Results

Measured on a Ryzen 7 7800X3D with Linux 7.4. "Rust" is the static binary of release 1.0.1. "Tuned" is the same code with fat LTO, one codegen unit and `panic = "abort"`.

| | Rust | Tuned | Blood |
|---|---:|---:|---:|
| **Size of the binary** | 2,704 kB | 1,953 kB | 542 kB |
| **Peak memory** in KiB: `--version` | 1,404 | 1,216 | 392 |
| put 1 file | 1,928 | 1,576 | 392 |
| list 10,000 items | 6,768 | 6,548 | 2,568 |
| empty 10,000 items | 8,316 | 8,000 | 3,592 |
| **System calls**: `--version` | 45 | 45 | 47 |
| put 1 file | 493 | 493 | 97 |
| list 10,000 items | 111,359 | 111,359 | 30,435 |
| empty 10,000 items | 282,205 | 282,205 | 150,492 |
| **Time on tmpfs** in ms: `--version` | 0.33 | 0.30 | 0.32 |
| list an empty trash | 1.02 | 1.03 | 0.79 |
| put 1 file | 1.80 | 1.74 | 0.58 |
| put 1000 files | 27.4 | 26.9 | 13.2 |
| put 1 file, by copy | 2.40 | 2.31 | 1.58 |
| restore 1000 files | 86.0 | 75.9 | 33.4 |
| list 10,000 items | 79.7 | 76.8 | 32.8 |
| empty 10,000 items | 279 | 274 | 179 |
| **Time on btrfs** in ms: put 1 file | 1.66 | 1.64 | 0.57 |
| put 1000 files | 56.1 | 55.5 | 36.9 |
| put 1 file, by copy | 3.92 | 3.87 | 3.50 |
| restore 1000 files | 124 | 111 | 65.0 |
| list 10,000 items | 110 | 107 | 59.4 |
| empty 10,000 items | 744 | 736 | 636 |
| **Build** in s: from nothing | 6.2 | | 1.3 |
| after an edit | 1.8 | | 0.8 |
| check after an edit | 0.16 | | 0.27 |

Times are medians from `bench.sh`. Memory is `ru_maxrss` from a small static launcher, since that number never falls below the memory of the launcher. Calls are counted by `strace -f`.

What makes the difference:

- **Size** comes from the language and from having no dependencies.
- **Time** does not need another language. Half or more of what a put, a list and an `empty` save is time in the kernel, because the port asks it less. A put looks for trash directories only on the filesystem of the file. The files of one command share the open directory they are in. A list reads each `.trashinfo` and looks at nothing else.
- Much of the rest is `std::path`, which goes through a path part by part: 86% of the instructions of the Rust restore, and more than a third of those of a list or a put. The port compares paths as bytes.
- Of each Rust put, 0.5 ms is the library `jiff` reading the names in `/etc/zoneinfo`.
- **Starting** is no faster. In a static binary, Blood's runtime first reads the whole environment to look for `BLOOD_THREADS`.

## How it is tested

Every call to the kernel about files goes through one service, `Os` in `src/os.blood`. `src/memory_tests.blood` implements it as a kernel in memory, with volumes, mounts and `syncfs`, so a test runs all of rip without a sandbox.

`src/crash_tests.blood` uses that for the guarantees of `docs/design.md` §0 and §5. Ten scenes make 70 calls that change something. At each of them, rip is killed, or the power goes and one volume falls back to its last `syncfs`, or the call fails with `EIO`, `ENOSPC` or `EACCES`. After each of these 420 runs every file must still be where it was or in the trash, and the next `empty` must leave nothing behind.

`src/reading_tests.blood` covers what others write: dates, ages, `.trashinfo` files, mountinfo, config files and command lines, also with random damage.

A descriptor is a linear value: a function that leaves one open does not compile.

## Differences from the Rust build

- Messages: errors show the usage line of the whole command. A wrong shell for `--completions` gets no tip. Ages and config files that are wrong get their own wording. Names in usage errors are escaped.
- The config file may not have strings in triple quotes, or escapes in strings.
- `.trashinfo` dates with a sign, a year of six digits or a day of one digit are refused. The zone name in brackets is not checked.
- A put does not warn about damaged trash directories on other filesystems.
- Filesystems of the kernel, such as proc, are not searched for trash directories.
