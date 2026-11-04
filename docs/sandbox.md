# Engine sandbox

`cs-engine --sandbox` locks itself down once its model is loaded. After that
it only computes and talks over the pipes it already holds. What each
operating system gets, and what that means for providers, is in
[`threat-model.md`](threat-model.md#engine-sandbox-by-operating-system).
This page covers how it works. Source: `engine/src/sandbox.cpp`.

## When

1. The engine handles `LOAD`: reads the weights, closes the model file.
2. If `LOAD` succeeded, it locks down, then writes `LOAD_OK`. The host never
   sees `LOAD_OK` from an engine that is not locked down.
3. If any required step fails, the engine writes `ERROR` (`INTERNAL`,
   message `sandbox lockdown failed: ...`) and exits with status 3.

The CPU thread pool starts on the first compute, after lockdown, so its
threads inherit the filter.

## Linux

Applied in this order:

1. `PR_SET_DUMPABLE 0`: no ptrace attach by same-user processes, no core.
2. `PR_SET_NO_NEW_PRIVS 1`: required for seccomp without privileges.
3. Landlock, if the kernel has it: a ruleset that handles every filesystem
   right of the running ABI (and TCP bind/connect from ABI 4, abstract
   UNIX sockets and signals from ABI 6) with **no rules**, so nothing can be
   opened, created or connected. Missing Landlock logs a warning and is not
   fatal; seccomp still blocks these calls. It must come before step 4,
   because creating the ruleset needs a free file descriptor.
4. rlimits: `RLIMIT_CORE` 0, `RLIMIT_NOFILE` = highest open fd + 1, so no new
   descriptor can be created even by an allowed syscall.
5. seccomp-BPF, installed with `SECCOMP_FILTER_FLAG_TSYNC` so every existing
   thread gets it too.

The seccomp filter:

- Checks the architecture first. Another ABI (i386 via `int 0x80`, x32)
  kills the process.
- Allows: `read`, `write`, `readv`, `writev`, `pread64`, `close`, `fstat`,
  `lseek`, `munmap`, `mremap`, `madvise`, `brk`, `futex`, `futex_waitv`,
  `set_robust_list`, `rseq`, `rt_sigprocmask`, `rt_sigaction`,
  `rt_sigreturn`, `sigaltstack`, `sched_yield`, `sched_getaffinity`,
  `getpid`, `gettid`, `getcpu`, `getrandom`, `membarrier`, clock and sleep
  calls, `restart_syscall`, `exit`, `exit_group`.
- Allows with argument checks:
  - `clone` only with both `CLONE_VM` and `CLONE_THREAD` (threads, not
    processes). `clone3` returns `ENOSYS`, so glibc falls back to `clone`.
  - `kill` and `tgkill` only to the engine's own pid.
  - `prlimit64` only to read limits.
  - `arch_prctl` only `ARCH_GET_XCOMP_PERM` / `ARCH_REQ_XCOMP_PERM` (x86-64;
    ggml asks for AMX state).
  - `mmap` and `mprotect` only without `PROT_EXEC`.
- Everything else fails with `EPERM`: all `open*`, `socket`, `connect`,
  `execve`, `fork`, `ptrace`, `ioctl`, `dup`, `pipe`, `newfstatat`, ...

With a GPU backend in use, `mmap`/`mprotect` with `PROT_EXEC` and `ioctl` are
allowed, because drivers need them. This mode is not tested.

Supported CPUs: x86-64 (tested) and aarch64 (not built or tested here). On
others `--sandbox` fails (exit 3).

## macOS

1. `RLIMIT_CORE` 0 and `RLIMIT_NOFILE` 64. Failure is fatal.
2. `sandbox_init` with an SBPL profile string. Failure is fatal.

Which profile depends on the backend the engine ended up on after `LOAD`:

- **CPU backend** (no GPU backend built in, no device present, or
  `--cpu-only`): a deny-default profile.

  ```scheme
  (version 1)
  (deny default)
  (allow process-info* (target self))
  (allow signal (target self))
  (allow sysctl-read)
  (allow file-read-data file-read-metadata
    (literal "/dev/null") (literal "/dev/random") (literal "/dev/urandom"))
  (deny network*) (deny system-socket)
  (deny process-fork) (deny process-exec*) (deny file-write*)
  ```

  No network use: `socket()` itself can still succeed (Seatbelt does not
  gate it; it does for `AF_INET` on macOS 14), but `connect`, `bind`,
  `listen` and sends are refused. No file opens except reading those three device nodes, no
  file creation or writes, no new processes, no Mach service lookups, no
  IOKit, no POSIX IPC, and signals only to itself. The engine keeps
  working on the pipes to the host, which were opened before lockdown and
  are not filesystem objects. `sysctl` reads stay allowed because libSystem and
  ggml query CPU counts and features through it.
- **GPU backend (Metal)**: `(allow default)` minus `network*`,
  `process-fork`, `process-exec*` and `file-write*`. Metal keeps talking to
  IOKit and to XPC services (it builds compute pipelines lazily through
  `MTLCompilerService`) and reads its caches, so a deny-default profile
  would break it. **With Metal, file reads are not restricted.** Builds made
  with `GGML_METAL=ON` (the default on Apple) use Metal whenever the Mac has
  a GPU; run providers with `--cpu-only` to get the strict profile.

`sandbox_init` is a deprecated API. It still works on current macOS, but may
stop working in a future release; the engine then refuses to run sandboxed.
Other limits: no syscall filter like seccomp (every BSD and Mach call stays
reachable, so the XNU attack surface is unchanged); the SBPL profile does not
stop a compromised engine from using CPU and memory or from writing whatever
it likes to its own pipe.

## Windows

The engine process is restricted in two places.

**Host side** (`crates/cs-engine-host/src/winjob.rs`). Right after spawning,
the node puts the engine into a job object whose only handle it holds:

- `KILL_ON_JOB_CLOSE`: the engine dies when the node does, even if the node
  crashes;
- with `--sandbox` also: one active process (no children), die on unhandled
  exception (no error dialog), and the UI restrictions below.

**Engine side** (`engine/src/sandbox.cpp`), after `LOAD`, in this order;
every step except the child-process policy is fatal on failure:

1. Its own job object: one active process, kill on job close (the handle is
   kept open), die on unhandled exception, UI restrictions (no desktop
   switching, display settings, exit-windows, global atoms, clipboard, system
   parameters, or USER handles of processes outside the job).
2. Process mitigation policies (`SetProcessMitigationPolicy`; they cannot be
   relaxed afterwards):
   - dynamic code prohibited (Arbitrary Code Guard): no new executable
     memory, no making memory executable. CPU backend only; with a GPU
     backend it stays allowed, because drivers may JIT;
   - extension points disabled: no AppInit DLLs, Winsock LSPs, global window
     hooks or IMEs;
   - image loads: no DLLs from remote (UNC) paths or from files with a Low
     mandatory label; System32 preferred;
   - strict handle checks: using an invalid handle raises an exception,
     which kills the process;
   - no child processes (`ProcessChildProcessPolicy`), best effort: Windows
     documents this policy for process creation, so if setting it at run
     time is refused only a warning is logged (the job limit already blocks
     children).
3. Every token privilege is removed except `SeChangeNotifyPrivilege`, so an
   engine started from an elevated node still cannot back up, restore,
   debug, take ownership, and so on.
4. The token's integrity level is lowered to **Low**. Files, registry keys
   and processes of the user are Medium by default and carry no-write-up
   labels (processes also no-read-up), so the engine can no longer write to
   them, delete them, or open another process of the user for memory access
   or code injection.

What Windows does **not** enforce:

- **Network**: not restricted. A compromised engine can open sockets and
  connect anywhere the user can. The only unprivileged way to deny it is an
  AppContainer without the `internetClient` capabilities, which must be set
  up at process creation (`PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`).
  Rust's `Command` cannot pass process attributes on stable, and an
  AppContainer cannot read the model store or the engine binary without
  extra ACL entries for its SID, so this is not implemented yet.
- **File reads**: not restricted. Low integrity blocks writes up, not reads.
  The engine can read any file the user can, including key files under the
  user's profile (they grant the user access).
- Writes to Low-integrity locations (for example
  `%USERPROFILE%\AppData\LocalLow`) remain possible.
- No system-call filter: the full Win32k and NT system call surface stays
  reachable. Win32k lockdown is not applied, because it is fatal for any
  later `user32` use and cannot be tested here.
- Restricting SIDs (a restricted token) cannot be added to a running
  process; that also needs process creation by the host.

## Testing

- `test_sandbox` (Linux, ctest) forks, loads, locks down, then checks that
  `FORWARD` still gives the same result and that `socket`, `open`, `openat`,
  `fopen`, `fork`, `execve`, executable `mmap`/`mprotect`, `dup` and `kill` of
  the parent all fail.
- `test_sandbox_macos` (macOS, ctest; runs in CI only) loads with the CPU
  backend, applies the strict profile to the whole test process, then checks
  that `FORWARD` still works (including on an engine whose thread pool starts
  after lockdown), that TCP `connect` to a listener opened before lockdown,
  TCP `bind`, UDP `sendto` and `AF_UNIX` `connect` fail, that opening the model,
  `/etc/hosts` and `/etc/passwd`, creating a file in `/tmp`, opening
  `/dev/null` for writing, `fork` and a second `LOAD` all fail, and that
  `/dev/urandom` can still be read.
- `test_sandbox_windows` (Windows, ctest; runs in CI only) locks down the
  whole test process, then checks that `FORWARD` still works, the token is at
  Low integrity, `CreateProcess`, `PAGE_EXECUTE_READWRITE` allocations,
  `VirtualProtect` to executable and creating a file in `%TEMP%` all fail.
- `pytest_e2e::test_sandbox_lockdown` runs the real binary with `--sandbox`
  and checks `/proc/PID/status` shows `Seccomp: 2` and `NoNewPrivs: 1`.
- The GPU relaxations (Linux and Windows) and the macOS Metal profile are not
  exercised by tests.
- Sanitizer builds: UBSan's `vptr` check is turned off (it needs `pipe2`
  after lockdown) and LeakSanitizer is turned off for the sandboxed process
  (it needs a non-thread `clone` at exit).
