// Post-load lockdown (docs/sandbox.md). Irreversible.
#pragma once

#include <string>

namespace cs::sandbox {

struct Report {
    bool no_new_privs = false;
    bool seccomp = false;
    int landlock_abi = 0;  // 0 = Landlock unavailable
    bool rlimits = false;
    bool job_object = false;          // Windows
    bool mitigations = false;         // Windows: ACG (CPU), extension points, image load, strict handles
    bool no_dynamic_code = false;     // Windows: Arbitrary Code Guard on
    bool child_process_policy = false;  // Windows: optional, the job already blocks children
    bool privileges_dropped = false;  // Windows
    bool low_integrity = false;       // Windows
    bool seatbelt = false;            // macOS
    bool seatbelt_strict = false;     // macOS: deny-default profile (CPU backend)
    std::string summary() const;
};

struct Options {
    // Relaxations a GPU driver needs after load (ioctl on device fds,
    // executable mappings for JIT-ed kernels). Off for the CPU backend.
    bool gpu = false;
};

// Restricts the calling process. Must run while the process is
// single-threaded or before any thread that needs restricting is created
// (seccomp is synced to all threads; Landlock applies to the caller and
// threads it creates afterwards). Returns false and sets `err` when a
// mandatory layer could not be applied; the caller must then exit.
bool lockdown(const Options& opts, Report& report, std::string& err);

}  // namespace cs::sandbox
