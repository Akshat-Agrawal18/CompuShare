#include "sandbox.hpp"

#include <cerrno>
#include <cstdint>
#include <cstring>
#include <string>

#include "log.hpp"

#if defined(__linux__)
#include <dirent.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <sched.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <unistd.h>

#include <cstddef>
#include <cstdlib>
#include <vector>
#elif defined(__APPLE__)
#include <sys/resource.h>
#include <unistd.h>
extern "C" int sandbox_init(const char* profile, uint64_t flags, char** errorbuf);
extern "C" void sandbox_free_error(char* errorbuf);
#elif defined(_WIN32)
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#endif

namespace cs::sandbox {

std::string Report::summary() const {
    std::string s;
    s += "no_new_privs=" + std::string(no_new_privs ? "on" : "off");
    s += " seccomp=" + std::string(seccomp ? "on" : "off");
    s += " landlock_abi=" + std::to_string(landlock_abi);
    s += " rlimits=" + std::string(rlimits ? "on" : "off");
#if defined(_WIN32)
    s += " job_object=" + std::string(job_object ? "on" : "off");
#endif
#if defined(__APPLE__)
    s += " seatbelt=" + std::string(seatbelt ? "on" : "off");
#endif
    return s;
}

#if defined(__linux__)

namespace {

#if defined(__x86_64__)
constexpr uint32_t kAuditArch = AUDIT_ARCH_X86_64;
#elif defined(__aarch64__)
constexpr uint32_t kAuditArch = AUDIT_ARCH_AARCH64;
#else
#define CS_NO_SECCOMP_ARCH 1
#endif

#ifndef SECCOMP_RET_KILL_PROCESS
#define SECCOMP_RET_KILL_PROCESS 0x80000000U
#endif

// ------------------------------------------------------------- seccomp --

class Bpf {
public:
    template <typename C, typename K>
    void stmt(C code, K k) {
        p_.push_back(sock_filter{static_cast<uint16_t>(code), 0, 0, static_cast<uint32_t>(k)});
    }
    template <typename C, typename K>
    void jump(C code, K k, int jt, int jf) {
        p_.push_back(sock_filter{static_cast<uint16_t>(code), static_cast<uint8_t>(jt),
                                 static_cast<uint8_t>(jf), static_cast<uint32_t>(k)});
    }
    void load_nr() { stmt(BPF_LD | BPF_W | BPF_ABS, offsetof(seccomp_data, nr)); }
    void load_arg_lo(int i) {
        stmt(BPF_LD | BPF_W | BPF_ABS,
             static_cast<uint32_t>(offsetof(seccomp_data, args) + static_cast<size_t>(i) * 8));
    }
    void load_arg_hi(int i) {
        stmt(BPF_LD | BPF_W | BPF_ABS,
             static_cast<uint32_t>(offsetof(seccomp_data, args) + static_cast<size_t>(i) * 8 + 4));
    }
    void ret(uint32_t v) { stmt(BPF_RET | BPF_K, v); }

    // if (nr == n) return v;   (A must hold nr)
    void allow_nr(long n) {
        jump(BPF_JMP | BPF_JEQ | BPF_K, static_cast<uint32_t>(n), 0, 1);
        ret(SECCOMP_RET_ALLOW);
    }
    void ret_nr(long n, uint32_t v) {
        jump(BPF_JMP | BPF_JEQ | BPF_K, static_cast<uint32_t>(n), 0, 1);
        ret(v);
    }
    // if (nr == n) { <block> }, where block always returns. A holds nr on
    // the fall-through path because the block never falls through.
    template <typename F>
    void when_nr(long n, F&& block) {
        const size_t at = p_.size();
        jump(BPF_JMP | BPF_JEQ | BPF_K, static_cast<uint32_t>(n), 0, 0);
        const size_t start = p_.size();
        block();
        p_[at].jf = static_cast<uint8_t>(p_.size() - start);
    }
    std::vector<sock_filter>& prog() { return p_; }

private:
    std::vector<sock_filter> p_;
};

constexpr uint32_t kErrno(int e) { return SECCOMP_RET_ERRNO | (static_cast<uint32_t>(e) & SECCOMP_RET_DATA); }

bool install_seccomp(const Options& opts, std::string& err) {
#if defined(CS_NO_SECCOMP_ARCH)
    (void)opts;
    err = "seccomp filter not implemented for this CPU architecture";
    return false;
#else
    const auto self = static_cast<uint32_t>(getpid());
    Bpf b;
    // Architecture check: anything else (e.g. i386 via int 0x80) is killed.
    b.stmt(BPF_LD | BPF_W | BPF_ABS, offsetof(seccomp_data, arch));
    b.jump(BPF_JMP | BPF_JEQ | BPF_K, kAuditArch, 1, 0);
    b.ret(SECCOMP_RET_KILL_PROCESS);
    b.load_nr();
#if defined(__x86_64__)
    // x32 ABI syscalls share the arch value; reject them.
    b.jump(BPF_JMP | BPF_JGE | BPF_K, 0x40000000u, 0, 1);
    b.ret(SECCOMP_RET_KILL_PROCESS);
#endif

    // Plain allowlist: I/O on fds the engine already holds, memory,
    // threading primitives, time, exit.
    const long allowed[] = {
        __NR_read, __NR_write, __NR_readv, __NR_writev, __NR_pread64, __NR_close,
        __NR_fstat, __NR_lseek, __NR_munmap, __NR_mremap, __NR_madvise, __NR_brk,
        __NR_futex, __NR_set_robust_list, __NR_rt_sigprocmask, __NR_rt_sigaction,
        __NR_rt_sigreturn, __NR_sigaltstack, __NR_exit, __NR_exit_group, __NR_sched_yield,
        __NR_sched_getaffinity, __NR_getpid, __NR_gettid, __NR_getrandom, __NR_clock_gettime,
        __NR_clock_getres, __NR_clock_nanosleep, __NR_nanosleep, __NR_gettimeofday,
        __NR_restart_syscall, __NR_membarrier, __NR_getcpu,
#ifdef __NR_rseq
        __NR_rseq,
#endif
#ifdef __NR_futex_waitv
        __NR_futex_waitv,
#endif
#ifdef __NR_time
        __NR_time,
#endif
    };
    for (long nr : allowed) b.allow_nr(nr);

    // clone: threads only (CLONE_VM | CLONE_THREAD must both be set).
    b.when_nr(__NR_clone, [&] {
        b.load_arg_lo(0);
        b.stmt(BPF_ALU | BPF_AND | BPF_K, CLONE_VM | CLONE_THREAD);
        b.jump(BPF_JMP | BPF_JEQ | BPF_K, CLONE_VM | CLONE_THREAD, 0, 1);
        b.ret(SECCOMP_RET_ALLOW);
        b.ret(kErrno(EPERM));
    });
#ifdef __NR_clone3
    // clone3 passes flags through a pointer seccomp cannot inspect; ENOSYS
    // makes glibc fall back to clone, which is checked above.
    b.ret_nr(__NR_clone3, kErrno(ENOSYS));
#endif

    // Signals only to ourselves (abort() uses tgkill(getpid(), ...)).
    const auto self_only = [&] {
        b.load_arg_lo(0);
        b.jump(BPF_JMP | BPF_JEQ | BPF_K, self, 0, 1);
        b.ret(SECCOMP_RET_ALLOW);
        b.ret(kErrno(EPERM));
    };
    b.when_nr(__NR_tgkill, self_only);
    b.when_nr(__NR_kill, self_only);

#if defined(__x86_64__)
    // arch_prctl(ARCH_GET_XCOMP_PERM / ARCH_REQ_XCOMP_PERM): ggml's CPU
    // backend asks for AMX tile state on every op check. Nothing else.
    b.when_nr(__NR_arch_prctl, [&] {
        b.load_arg_lo(0);
        b.jump(BPF_JMP | BPF_JEQ | BPF_K, 0x1022, 1, 0);
        b.jump(BPF_JMP | BPF_JEQ | BPF_K, 0x1023, 0, 1);
        b.ret(SECCOMP_RET_ALLOW);
        b.ret(kErrno(EPERM));
    });
#endif

    // prlimit64 read-only (new_limit == NULL).
    b.when_nr(__NR_prlimit64, [&] {
        b.load_arg_lo(2);
        b.jump(BPF_JMP | BPF_JEQ | BPF_K, 0, 0, 3);
        b.load_arg_hi(2);
        b.jump(BPF_JMP | BPF_JEQ | BPF_K, 0, 0, 1);
        b.ret(SECCOMP_RET_ALLOW);
        b.ret(kErrno(EPERM));
    });

    if (opts.gpu) {
        b.allow_nr(__NR_mmap);
        b.allow_nr(__NR_mprotect);
        b.allow_nr(__NR_ioctl);
    } else {
        // No new executable memory.
        const auto no_exec = [&] {
            b.load_arg_lo(2);
            b.jump(BPF_JMP | BPF_JSET | BPF_K, PROT_EXEC, 1, 0);
            b.ret(SECCOMP_RET_ALLOW);
            b.ret(kErrno(EPERM));
        };
        b.when_nr(__NR_mmap, no_exec);
        b.when_nr(__NR_mprotect, no_exec);
    }

    // Everything else: socket, connect, open*, execve, ptrace, ... -> EPERM.
    b.ret(kErrno(EPERM));

    auto& prog = b.prog();
    if (prog.size() > BPF_MAXINSNS) {
        err = "seccomp program too large";
        return false;
    }
    sock_fprog fprog{};
    fprog.len = static_cast<unsigned short>(prog.size());
    fprog.filter = prog.data();
    const long rc = syscall(__NR_seccomp, SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_TSYNC, &fprog);
    if (rc != 0) {
        err = rc > 0 ? "seccomp TSYNC failed for thread " + std::to_string(rc)
                     : std::string("seccomp: ") + std::strerror(errno);
        return false;
    }
    return true;
#endif
}

// ------------------------------------------------------------ Landlock --

#ifndef __NR_landlock_create_ruleset
#define __NR_landlock_create_ruleset 444
#define __NR_landlock_restrict_self 446
#endif

struct LandlockAttr {  // struct landlock_ruleset_attr, ABI 6 layout
    uint64_t handled_access_fs;
    uint64_t handled_access_net;
    uint64_t scoped;
};

int apply_landlock(std::string& note) {
    const long abi = syscall(__NR_landlock_create_ruleset, nullptr, 0, 1u /*VERSION*/);
    if (abi < 1) {
        note = std::string("Landlock unavailable: ") + std::strerror(errno);
        return 0;
    }
    LandlockAttr attr{};
    attr.handled_access_fs = (1ull << 13) - 1;      // ABI 1: EXECUTE .. MAKE_SYM
    if (abi >= 2) attr.handled_access_fs |= 1ull << 13;  // REFER
    if (abi >= 3) attr.handled_access_fs |= 1ull << 14;  // TRUNCATE
    if (abi >= 5) attr.handled_access_fs |= 1ull << 15;  // IOCTL_DEV
    size_t size = sizeof(uint64_t);
    if (abi >= 4) {
        attr.handled_access_net = (1ull << 0) | (1ull << 1);  // BIND_TCP | CONNECT_TCP
        size = 2 * sizeof(uint64_t);
    }
    if (abi >= 6) {
        attr.scoped = (1ull << 0) | (1ull << 1);  // ABSTRACT_UNIX_SOCKET | SIGNAL
        size = sizeof(LandlockAttr);
    }
    const long fd = syscall(__NR_landlock_create_ruleset, &attr, size, 0u);
    if (fd < 0) {
        note = std::string("landlock_create_ruleset: ") + std::strerror(errno);
        return 0;
    }
    // No rules: nothing may be opened, created or connected from now on.
    const long rc = syscall(__NR_landlock_restrict_self, fd, 0u);
    const int saved = errno;
    close(static_cast<int>(fd));
    if (rc != 0) {
        note = std::string("landlock_restrict_self: ") + std::strerror(saved);
        return 0;
    }
    return static_cast<int>(abi);
}

// ------------------------------------------------------------- rlimits --

int highest_open_fd() {
    int hi = 2;
    if (DIR* d = opendir("/proc/self/fd")) {
        const int self_fd = dirfd(d);
        while (dirent* e = readdir(d)) {
            char* end = nullptr;
            const long v = std::strtol(e->d_name, &end, 10);
            if (end != e->d_name && *end == '\0' && v != self_fd && v > hi) {
                hi = static_cast<int>(v);
            }
        }
        closedir(d);
    } else {
        hi = 63;
    }
    return hi;
}

bool apply_rlimits(std::string& err) {
    rlimit core{0, 0};
    if (setrlimit(RLIMIT_CORE, &core) != 0) {
        err = std::string("RLIMIT_CORE: ") + std::strerror(errno);
        return false;
    }
    const auto n = static_cast<rlim_t>(highest_open_fd()) + 1;
    rlimit nofile{n, n};
    if (setrlimit(RLIMIT_NOFILE, &nofile) != 0) {
        err = std::string("RLIMIT_NOFILE: ") + std::strerror(errno);
        return false;
    }
    return true;
}

}  // namespace

bool lockdown(const Options& opts, Report& report, std::string& err) {
    if (prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) != 0) {
        err = std::string("PR_SET_DUMPABLE: ") + std::strerror(errno);
        return false;
    }
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0) {
        err = std::string("PR_SET_NO_NEW_PRIVS: ") + std::strerror(errno);
        return false;
    }
    report.no_new_privs = true;
    // Landlock first: creating its ruleset needs a free fd, which the
    // RLIMIT_NOFILE step below takes away.
    std::string note;
    report.landlock_abi = apply_landlock(note);
    if (report.landlock_abi == 0) CS_LOG_WARN("%s; continuing with seccomp only", note.c_str());
    if (!apply_rlimits(err)) return false;
    report.rlimits = true;
    if (!install_seccomp(opts, err)) return false;
    report.seccomp = true;
    return true;
}


#elif defined(__APPLE__)

bool lockdown(const Options& opts, Report& report, std::string& err) {
    (void)opts;
    rlimit core{0, 0};
    setrlimit(RLIMIT_CORE, &core);
    rlimit nofile{};
    if (getrlimit(RLIMIT_NOFILE, &nofile) == 0) {
        nofile.rlim_cur = nofile.rlim_max = 64;
        setrlimit(RLIMIT_NOFILE, &nofile);
    }
    report.rlimits = true;
    static const char* kProfile =
        "(version 1)"
        "(allow default)"
        "(deny network*)"
        "(deny process-fork)"
        "(deny process-exec*)"
        "(deny file-write*)";
    char* sberr = nullptr;
    if (sandbox_init(kProfile, 0, &sberr) != 0) {
        err = std::string("sandbox_init: ") + (sberr ? sberr : "unknown error");
        if (sberr) sandbox_free_error(sberr);
        return false;
    }
    report.seatbelt = true;
    return true;
}

#elif defined(_WIN32)

bool lockdown(const Options& opts, Report& report, std::string& err) {
    (void)opts;
    HANDLE job = CreateJobObjectW(nullptr, nullptr);
    if (job == nullptr) {
        err = "CreateJobObject failed: " + std::to_string(GetLastError());
        return false;
    }
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION info{};
    info.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS |
        JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
    info.BasicLimitInformation.ActiveProcessLimit = 1;  // no child processes
    if (!SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info, sizeof(info))) {
        err = "SetInformationJobObject failed: " + std::to_string(GetLastError());
        CloseHandle(job);
        return false;
    }
    JOBOBJECT_BASIC_UI_RESTRICTIONS ui{};
    ui.UIRestrictionsClass = JOB_OBJECT_UILIMIT_DESKTOP | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS |
                             JOB_OBJECT_UILIMIT_EXITWINDOWS | JOB_OBJECT_UILIMIT_GLOBALATOMS |
                             JOB_OBJECT_UILIMIT_HANDLES | JOB_OBJECT_UILIMIT_READCLIPBOARD |
                             JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS |
                             JOB_OBJECT_UILIMIT_WRITECLIPBOARD;
    SetInformationJobObject(job, JobObjectBasicUIRestrictions, &ui, sizeof(ui));
    if (!AssignProcessToJobObject(job, GetCurrentProcess())) {
        err = "AssignProcessToJobObject failed: " + std::to_string(GetLastError());
        CloseHandle(job);
        return false;
    }
    // The handle is intentionally kept open for the life of the process.
    report.job_object = true;
    return true;
}

#else

bool lockdown(const Options&, Report&, std::string& err) {
    err = "no sandbox implementation for this platform";
    return false;
}

#endif

}  // namespace cs::sandbox
