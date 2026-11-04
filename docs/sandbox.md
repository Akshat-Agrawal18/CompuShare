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

`RLIMIT_CORE` 0, `RLIMIT_NOFILE` 64, then `sandbox_init` with the profile
`(allow default) (deny network*) (deny process-fork) (deny process-exec*)
(deny file-write*)`. File reads stay allowed. Not tested here.

## Windows

The process joins a new job object: one active process (no children), kill on
job close, die on unhandled exception, UI restrictions (desktop, clipboard,
global atoms, handles of other processes). Network and files are not
restricted. Not tested here.

## Testing

- `test_sandbox` (Linux, ctest) forks, loads, locks down, then checks that
  `FORWARD` still gives the same result and that `socket`, `open`, `openat`,
  `fopen`, `fork`, `execve`, executable `mmap`/`mprotect`, `dup` and `kill` of
  the parent all fail.
- `pytest_e2e::test_sandbox_lockdown` runs the real binary with `--sandbox`
  and checks `/proc/PID/status` shows `Seccomp: 2` and `NoNewPrivs: 1`.
- Sanitizer builds: UBSan's `vptr` check is turned off (it needs `pipe2`
  after lockdown) and LeakSanitizer is turned off for the sandboxed process
  (it needs a non-thread `clone` at exit).
