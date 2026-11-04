// macOS lockdown test. Seatbelt cannot be undone, and fork() in a process
// that has initialised Apple frameworks is unsafe, so the whole test binary
// is the sandboxed process: it loads, locks down with the strict (CPU)
// profile, then checks that inference still works while network use, file
// opens, file creation and new processes are refused. Every check runs and
// all failures are reported together.
#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include <cerrno>
#include <cstdlib>
#include <thread>

#include "sandbox.hpp"
#include "test_util.hpp"

using namespace cstest;

namespace {

std::vector<std::string> g_failures;

void expect(bool ok, const std::string& what) {
    std::fprintf(stderr, "  %s %s%s\n", ok ? "ok  " : "FAIL", what.c_str(),
                 ok ? "" : (" (errno " + std::to_string(errno) + ")").c_str());
    if (!ok) g_failures.push_back(what);
}

// Returns a socket of `type` that the sandbox let us create, or -1. Creation
// itself is not gated by Seatbelt for AF_INET / AF_UNIX; use is.
int new_socket(int domain, int type, const char* what) {
    errno = 0;
    const int s = socket(domain, type, 0);
    std::fprintf(stderr, "  info socket(%s) %s\n", what, s >= 0 ? "created" : "refused");
    return s;
}

}  // namespace

TEST(macos_lockdown) {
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

    // Listeners created before lockdown, so a refused connect proves the
    // sandbox, not a missing peer.
    const int tcp_listener = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(tcp_listener >= 0);
    sockaddr_in tcp{};
    tcp.sin_family = AF_INET;
    tcp.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    socklen_t tcp_len = sizeof(tcp);
    CHECK(bind(tcp_listener, reinterpret_cast<sockaddr*>(&tcp), sizeof(tcp)) == 0);
    CHECK(listen(tcp_listener, 4) == 0);
    CHECK(getsockname(tcp_listener, reinterpret_cast<sockaddr*>(&tcp), &tcp_len) == 0);
    const std::string unix_path = "/tmp/cs-sbx-" + std::to_string(getpid()) + ".sock";
    unlink(unix_path.c_str());
    const int unix_listener = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(unix_listener >= 0);
    sockaddr_un un{};
    un.sun_family = AF_UNIX;
    std::snprintf(un.sun_path, sizeof(un.sun_path), "%s", unix_path.c_str());
    CHECK(bind(unix_listener, reinterpret_cast<sockaddr*>(&un), sizeof(un)) == 0);
    CHECK(listen(unix_listener, 4) == 0);

    const std::string created = "/tmp/cs-sandbox-test-" + std::to_string(getpid());
    cs::sandbox::Options opts;  // CPU backend: strict profile
    cs::sandbox::Report rep;
    std::string err;
    CHECK_MSG(cs::sandbox::lockdown(opts, rep, err), err);
    std::fprintf(stderr, "lockdown: %s\n", rep.summary().c_str());
    CHECK(rep.seatbelt && rep.seatbelt_strict && rep.rlimits);

    // Inference still works, on both engines.
    expect(max_abs_diff(warm.forward(sid(1), 0, x), expected) <= 1e-6f * max_abs(expected),
           "forward after lockdown");
    expect(max_abs_diff(cold.forward(sid(1), 0, x), expected) <= 1e-6f * max_abs(expected),
           "forward with a thread pool started after lockdown");
    int v = 0;
    std::thread t([&] { v = 1; });
    t.join();
    expect(v == 1, "thread creation");

    // Files: no opens except the allowed device nodes, nothing created.
    errno = 0;
    int fd = open(created.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0600);
    expect(fd == -1, "create " + created + " refused");
    errno = 0;
    fd = open(model("tiny-f32.gguf").c_str(), O_RDONLY);
    expect(fd == -1, "open model file refused");
    errno = 0;
    fd = open("/etc/hosts", O_RDONLY);
    expect(fd == -1, "open /etc/hosts refused");
    errno = 0;
    expect(std::fopen("/etc/passwd", "rb") == nullptr, "fopen /etc/passwd refused");
    errno = 0;
    fd = open("/dev/null", O_WRONLY);
    expect(fd == -1, "open /dev/null for writing refused");
    errno = 0;
    fd = open("/dev/urandom", O_RDONLY);
    unsigned char b[8];
    expect(fd >= 0 && read(fd, b, sizeof(b)) == static_cast<ssize_t>(sizeof(b)),
           "read /dev/urandom allowed");
    if (fd >= 0) close(fd);

    // Network: whatever socket() returns, nothing can be connected, bound,
    // or sent.
    if (int s = new_socket(AF_INET, SOCK_STREAM, "AF_INET, SOCK_STREAM"); s >= 0) {
        errno = 0;
        expect(connect(s, reinterpret_cast<sockaddr*>(&tcp), sizeof(tcp)) == -1,
               "TCP connect to 127.0.0.1 refused");
        close(s);
    }
    if (int s = new_socket(AF_INET, SOCK_STREAM, "AF_INET, SOCK_STREAM"); s >= 0) {
        sockaddr_in any{};
        any.sin_family = AF_INET;
        any.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        errno = 0;
        expect(bind(s, reinterpret_cast<sockaddr*>(&any), sizeof(any)) == -1,
               "TCP bind refused");
        close(s);
    }
    if (int s = new_socket(AF_INET, SOCK_DGRAM, "AF_INET, SOCK_DGRAM"); s >= 0) {
        errno = 0;
        expect(sendto(s, "x", 1, 0, reinterpret_cast<sockaddr*>(&tcp), sizeof(tcp)) == -1,
               "UDP sendto refused");
        close(s);
    }
    if (int s = new_socket(AF_UNIX, SOCK_STREAM, "AF_UNIX, SOCK_STREAM"); s >= 0) {
        errno = 0;
        expect(connect(s, reinterpret_cast<sockaddr*>(&un), sizeof(un)) == -1,
               "UNIX connect refused");
        close(s);
    }
    // No new processes.
    errno = 0;
    const pid_t pid = fork();
    if (pid == 0) _exit(0);
    expect(pid == -1, "fork refused");

    // Another engine cannot load anything any more.
    Client late;
    late.hello();
    Response r = late.call(MsgType::Load, Client::load_payload(model("tiny-f32.gguf"), 1, 0, 1));
    expect(r.is_error(), "second LOAD refused");

    std::string all;
    for (const auto& f : g_failures) all += "\n    " + f;
    CHECK_MSG(g_failures.empty(), all);
}

int main(int argc, char** argv) { return cstest::run_all(argc, argv); }
