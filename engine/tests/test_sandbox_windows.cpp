// Windows lockdown test. Job membership, mitigation policies and the lowered
// integrity level cannot be undone, so the whole test binary is the
// sandboxed process: it loads, locks down, then checks that inference still
// works while child processes, executable memory and writes to the user's
// files are refused. Reads and network are not restricted on Windows
// (docs/sandbox.md), so they are not checked here.
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>

#include <string>
#include <thread>

#include "sandbox.hpp"
#include "test_util.hpp"

using namespace cstest;

namespace {

DWORD integrity_rid() {
    HANDLE token = nullptr;
    CHECK(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token));
    alignas(8) unsigned char buf[64 + SECURITY_MAX_SID_SIZE];
    DWORD len = 0;
    const BOOL ok = GetTokenInformation(token, TokenIntegrityLevel, buf,
                                        static_cast<DWORD>(sizeof(buf)), &len);
    CloseHandle(token);
    CHECK(ok);
    const auto* label = reinterpret_cast<const TOKEN_MANDATORY_LABEL*>(buf);
    const DWORD n = *GetSidSubAuthorityCount(label->Label.Sid);
    return *GetSidSubAuthority(label->Label.Sid, n - 1);
}

}  // namespace

TEST(windows_lockdown) {
    const auto x = random_hidden(6, 64, 21);
    // `warm` computes before lockdown; `cold` has loaded but not computed,
    // so its CPU thread pool is created after lockdown.
    Client warm;
    warm.hello();
    warm.load(model("tiny-f32.gguf"), 1, 0, 4);
    warm.open(sid(1), 64);
    const auto expected = warm.forward(sid(1), 0, x);
    Client cold;
    cold.hello();
    cold.load(model("tiny-f32.gguf"), 1, 0, 4);
    cold.open(sid(1), 64);

    wchar_t tmp[MAX_PATH + 1];
    const DWORD tn = GetTempPathW(MAX_PATH + 1, tmp);
    CHECK(tn > 0 && tn <= MAX_PATH);
    const std::wstring created =
        std::wstring(tmp) + L"cs-sandbox-test-" + std::to_wstring(GetCurrentProcessId());

    cs::sandbox::Options opts;  // CPU backend
    cs::sandbox::Report rep;
    std::string err;
    CHECK_MSG(cs::sandbox::lockdown(opts, rep, err), err);
    std::fprintf(stderr, "lockdown: %s\n", rep.summary().c_str());
    CHECK(rep.job_object && rep.mitigations && rep.no_dynamic_code && rep.privileges_dropped &&
          rep.low_integrity);
    CHECK(integrity_rid() == SECURITY_MANDATORY_LOW_RID);

    // Inference still works, on both engines.
    CHECK(max_abs_diff(warm.forward(sid(1), 0, x), expected) <= 1e-6f * max_abs(expected));
    CHECK(max_abs_diff(cold.forward(sid(1), 0, x), expected) <= 1e-6f * max_abs(expected));
    int v = 0;
    std::thread t([&] { v = 1; });
    t.join();
    CHECK(v == 1);

    // No child processes (job active-process limit).
    std::wstring cmd = L"cmd.exe /c exit 0";
    STARTUPINFOW si{};
    si.cb = static_cast<DWORD>(sizeof(si));
    PROCESS_INFORMATION pi{};
    const BOOL spawned =
        CreateProcessW(nullptr, cmd.data(), nullptr, nullptr, FALSE, 0, nullptr, nullptr, &si, &pi);
    if (spawned) {
        TerminateProcess(pi.hProcess, 1);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
    }
    CHECK_MSG(!spawned, "CreateProcess succeeded");

    // No new executable memory (Arbitrary Code Guard).
    void* rwx = VirtualAlloc(nullptr, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
    CHECK_MSG(rwx == nullptr, "PAGE_EXECUTE_READWRITE allocation succeeded");
    void* rw = VirtualAlloc(nullptr, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    CHECK(rw != nullptr);
    DWORD old = 0;
    CHECK_MSG(!VirtualProtect(rw, 4096, PAGE_EXECUTE_READ, &old), "VirtualProtect to RX succeeded");
    VirtualFree(rw, 0, MEM_RELEASE);

    // No writes to the user's (medium-integrity) files.
    HANDLE f = CreateFileW(created.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_NEW,
                           FILE_ATTRIBUTE_NORMAL, nullptr);
    if (f != INVALID_HANDLE_VALUE) {
        CloseHandle(f);
        DeleteFileW(created.c_str());
    }
    CHECK_MSG(f == INVALID_HANDLE_VALUE, "created a file in %TEMP%");
}

int main(int argc, char** argv) { return cstest::run_all(argc, argv); }
