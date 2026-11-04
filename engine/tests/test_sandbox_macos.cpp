// macOS lockdown test. Seatbelt cannot be undone, and fork() in a process
// that has initialised Apple frameworks is unsafe, so the whole test binary
// is the sandboxed process: it loads, locks down with the strict (CPU)
// profile, then checks that inference still works while sockets, file opens,
// file creation and new processes are refused.
#include <fcntl.h>
#include <sys/socket.h>
#include <unistd.h>

#include <cerrno>
#include <cstdlib>
#include <thread>

#include "sandbox.hpp"
#include "test_util.hpp"

using namespace cstest;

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

    const std::string created = "/tmp/cs-sandbox-test-" + std::to_string(getpid());
    cs::sandbox::Options opts;  // CPU backend: strict profile
    cs::sandbox::Report rep;
    std::string err;
    CHECK_MSG(cs::sandbox::lockdown(opts, rep, err), err);
    std::fprintf(stderr, "lockdown: %s\n", rep.summary().c_str());
    CHECK(rep.seatbelt && rep.seatbelt_strict && rep.rlimits);

    // Inference still works, on both engines.
    CHECK(max_abs_diff(warm.forward(sid(1), 0, x), expected) <= 1e-6f * max_abs(expected));
    CHECK(max_abs_diff(cold.forward(sid(1), 0, x), expected) <= 1e-6f * max_abs(expected));
    int v = 0;
    std::thread t([&] { v = 1; });
    t.join();
    CHECK(v == 1);

    // No network.
    int s = socket(AF_INET, SOCK_STREAM, 0);
    CHECK_MSG(s == -1, "socket(AF_INET) succeeded");
    s = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK_MSG(s == -1, "socket(AF_UNIX) succeeded");
    // No new files, no reads of existing ones (model, system files).
    int fd = open(created.c_str(), O_WRONLY | O_CREAT | O_EXCL, 0600);
    CHECK_MSG(fd == -1, "created " + created);
    fd = open(model("tiny-f32.gguf").c_str(), O_RDONLY);
    CHECK_MSG(fd == -1, "opened the model file");
    fd = open("/etc/hosts", O_RDONLY);
    CHECK_MSG(fd == -1, "opened /etc/hosts");
    CHECK(std::fopen("/etc/passwd", "rb") == nullptr);
    // The allowed device nodes still open, read-only.
    fd = open("/dev/urandom", O_RDONLY);
    CHECK_MSG(fd >= 0, "cannot open /dev/urandom");
    unsigned char b[8];
    CHECK(read(fd, b, sizeof(b)) == static_cast<ssize_t>(sizeof(b)));
    close(fd);
    fd = open("/dev/null", O_WRONLY);
    CHECK_MSG(fd == -1, "opened /dev/null for writing");
    // No new processes.
    const pid_t pid = fork();
    if (pid == 0) _exit(0);
    CHECK_MSG(pid == -1, "fork succeeded");
    // Another engine cannot load anything any more.
    Client late;
    late.hello();
    Response r = late.call(MsgType::Load, Client::load_payload(model("tiny-f32.gguf"), 1, 0, 1));
    CHECK(r.is_error());
}

int main(int argc, char** argv) { return cstest::run_all(argc, argv); }
