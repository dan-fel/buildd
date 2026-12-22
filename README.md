# buildd

One daemon for Cargo builds across Git worktrees, locally or over SSH.

When several worktrees build independently, each keeps its own `target/`
and each Cargo process competes for the machine's cores. buildd gives them
a small pool of warm build slots and one CPU, memory and disk budget per
host. Related worktrees reuse compiled code, identical requests share a
build, and every result names the exact source snapshot it compiled.

## Get started

Requires Git, Rust 1.95+ and macOS, Linux or Windows.

```sh
cargo install --path . --root ~/.local
```

With `~/.local/bin` on your `PATH`, run from any Git worktree:

```sh
buildd check -p my-crate               # starts the daemon on first use
buildd test -p my-crate -- some_test   # familiar Cargo arguments
buildd clippy --workspace --all-targets -- -D warnings
buildd plan test --workspace           # preview placement without building
buildd top                             # live builds, queues and resources
buildd failures                        # recent failures and their logs
buildd waits                           # how long builds kept you waiting, and where
buildd waits --hosts                   # plus per-host cache, eviction and reservation health
```

Use `buildd help` for all commands and options. buildd's options go before
Cargo's arguments; buildd manages the target directory and parallelism.
Ctrl-C withdraws your request and stops the build if nobody else needs it.

![buildd top showing builds and queues across two hosts (test fixture)](assets/top.svg)

## How it works

```text
worktree A ─┐                     ┌─ slot 0: checkout + warm target/
worktree B ─┼─ snapshot → daemon ─┼─ slot 1: checkout + warm target/
worktree C ─┘                     └─ SSH → remote daemon
```

1. **Snapshot the source.** A private Git index captures your current files,
   including uncommitted changes, without touching your worktree or staging
   area. The tree ID identifies exactly what will be built.
2. **Combine work.** Identical requests join one build. A newer request from
   the same worktree replaces its older queued request.
3. **Reuse a warm slot.** The scheduler favors slots with less to recompile.
   Each slot owns a fixed checkout path and its own `target/`, so Cargo's
   incremental state stays useful across worktrees and daemon restarts.
4. **Build within the host's budget.** Running builds share compiler job
   tokens. Memory estimates decide what can start; disk pressure evicts old
   artifacts from idle slots. Output streams back with the source tree ID.

Memory reservations use past peaks, not OS limits. By default, an unfamiliar
compilation runs alone to learn its memory needs. Optional branch prewarming
can prepare caches while the host is otherwise idle.

On a machine with memory to spare, slots can keep incremental caches there.
They are most of what builds write to disk, and a restart only costs the time
to make them again:

```toml
incremental_dir = "/dev/shm/buildd"
incremental_gib = 100   # on top of memory_gib
```

## Use other machines

Install buildd and the required toolchains on each host, then add a remote
to the local daemon's `config.toml`:

```toml
[[remote]]
name = "pc"
ssh = "me@pc.example"
os = "linux"
command = "bash -lc 'buildd serve'"
```

```sh
buildd test --os linux --workspace     # choose a Linux host
buildd test --host pc -p my-crate      # choose a specific host
buildd run --host pc --exclusive -- ./benchmark.sh
buildd run --host pc --urgent --keep-target release -- ./release.sh
```

buildd transfers the snapshot with Git over SSH and streams results back.
Each host keeps its own slots and budgets. Without a host or OS constraint,
buildd sends a build to an enabled host that can start it now, the one whose
own history says it builds that selection soonest, then by load and cache
reuse. A host that gives a build up before starting it, such as one short of
disk, passes it to the next. Use `buildd hosts disable local` to send new
builds elsewhere.

`--exclusive` waits for existing builds, then runs alone among all work
managed by that host's daemon. `--urgent` does not wait: it goes ahead of
every other build on the host, stops the ones running there and queues
them again at their places, and starts nothing else until urgent work is
done. Their clients hear that they were stopped and see them start over.

`run` executes any command on the same snapshot a Cargo build would use.
Cargo it starts gets a fresh target that goes with the run, or with
`--keep-target NAME` a checkout and target its slot keeps between runs into
`NAME`, so a release script compiles only what changed since its last run;
other trees built in the slot never touch them. Such a run returns to the
slot that keeps its target and waits for it while it is busy. Kept targets
come on top of `disk_gib`: eviction gives one up whole, and only to keep the
volume's free-disk floor, after everything else. One no run has used for
`kept_unused_days` (7) is deleted, short of disk or not.

A `[[prewarm]]` entry in `config.toml` builds each new commit of a branch as
optional work, which runs only while the host has no other work: any build
someone asks for stops it, and it continues from what it compiled once the
host is idle again. A run into a kept target there keeps that target at the
branch's latest commit, so a release of that commit finds nothing left to
compile. A branch that has not moved for a day is built again, which keeps its
kept targets in use:

```toml
[[prewarm]]
repository = "/work/app"
branch = "main"
host = "pc"
builds = [["run", "--keep-target", "release", "--", "./release.sh"]]
```

A Windows machine can build for the others, with `os = "windows"` and `command = "buildd serve"`. Its daemon sends nothing on to other machines, and a cancelled build stops at once, without the grace period Unix builds get.

## Configuration and limits

State lives in `$BUILDD_HOME`: by default `~/Library/Caches/buildd` on macOS
or `~/.cache/buildd` on Linux. Set budgets in its `config.toml` with `slots`,
`jobs`, `test_jobs`, `memory_gib` and `disk_gib`. Defaults allow two concurrent
builds per repository and share the available CPUs. Disk admission keeps
15 GiB free plus the output each running build is expected to add: what
the same kind of build last added to its slot, or 10 GiB for a build
without history. A queued build tells its client why it waits, with the
numbers. When free disk is short, nothing runs and idle artifacts cannot
cover it, the build is refused after two minutes (`disk_wait_secs`) instead
of waiting for space nobody frees. See
[the configuration fields](src/config.rs) for all settings and defaults.
Restart daemons after configuration changes or upgrades, once active work
has finished.

Builds run below interactive work, so the apps you use stay responsive and
builds take the processors nobody else needs. Cargo and everything it
starts run in the utility QoS class on macOS, and at nice 10 with
`SCHED_BATCH` and the lowest best-effort I/O priority on Linux. Set
`priority = "normal"` in a host's `config.toml` to build at the daemon's own
priority. `--exclusive` work always runs at the daemon's own priority, so
measurements are not slowed or skewed, and so does `--urgent` work.

- Files ignored by Git are omitted unless already tracked. Generated inputs
  must be tracked or created during the build.
- Builds use the daemon's environment. Pass compiler flags with
  `--rustflags`; the client's environment is not forwarded.
- Build products stay on the machine that built them. Use `--copy-to DIR`
  to export executables after success.
- With `cargo-nextest` installed, `buildd nextest --workspace` can skip
  unchanged test binaries that already passed. Use `--rerun-all` to force
  them to run; use `buildd test --doc` for doctests.
