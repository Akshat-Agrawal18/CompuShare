// Linux lockdown test: in a forked child, load a model, lock down, then check
// that inference still works while new files, sockets, processes and
// executable memory are refused.
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

#include <cerrno>
#include <thread>

#include "sandbox.hpp"
#include "test_util.hpp"

using namespace cstest;

namespace {

// Each failed expectation exits the child with a distinct code.
#define EXPECT_CHILD(cond, code)                                     \
    do {                                                             \
        if (!(cond)) {                                               \
            std::fprintf(stderr, "child check %d failed: %s (errno %d)\n", code, #cond, errno); \
            _exit(code);                                             \
        }                                                            \
    } while (0)

int run_child(const std::vector<float>& x, const std::vector<float>& expected) {
    Client c;
    c.hello();
    c.load(model("tiny-f32.gguf"), 1, 0, 4);
    c.open(sid(1), 64);

    cs::sandbox::Options opts;
    cs::sandbox::Report rep;
    std::string err;
    EXPECT_CHILD(cs::sandbox::lockdown(opts, rep, err), 10);
    std::fprintf(stderr, "lockdown: %s\n", rep.summary().c_str());
    EXPECT_CHILD(rep.seccomp && rep.no_new_privs && rep.rlimits, 11);

    // Inference works; the CPU thread pool is created now, after lockdown.
    const auto y = c.forward(sid(1), 0, x);
    EXPECT_CHILD(max_abs_diff(y, expected) <= 1e-6f * max_abs(expected), 12);
    c.open(sid(2), 32);
    const auto y2 = c.forward(sid(2), 0, x);
    EXPECT_CHILD(max_abs_diff(y2, expected) <= 1e-6f * max_abs(expected), 13);

    // Threads can still be created (clone3 -> ENOSYS -> clone with CLONE_THREAD).
    int v = 0;
    std::thread t([&] { v = 1; });
    t.join();
    EXPECT_CHILD(v == 1, 14);

    errno = 0;
    EXPECT_CHILD(socket(AF_INET, SOCK_STREAM, 0) == -1 && errno == EPERM, 20);
    errno = 0;
    EXPECT_CHILD(socket(AF_UNIX, SOCK_STREAM, 0) == -1 && errno == EPERM, 21);
    errno = 0;
    EXPECT_CHILD(open("/etc/hostname", O_RDONLY) == -1 && errno == EPERM, 22);
    errno = 0;
    EXPECT_CHILD(openat(AT_FDCWD, "/tmp/cs-sandbox-test", O_WRONLY | O_CREAT, 0600) == -1 &&
                     errno == EPERM, 23);
    errno = 0;
    EXPECT_CHILD(fopen(model("tiny-f32.gguf").c_str(), "rb") == nullptr, 24);
    errno = 0;
    EXPECT_CHILD(fork() == -1 && errno == EPERM, 25);
    errno = 0;
    char* const argv[] = {const_cast<char*>("/bin/true"), nullptr};
    EXPECT_CHILD(execve("/bin/true", argv, nullptr) == -1 && errno == EPERM, 26);
    errno = 0;
    void* p = mmap(nullptr, 4096, PROT_READ | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    EXPECT_CHILD(p == MAP_FAILED && errno == EPERM, 27);
    void* rw = mmap(nullptr, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    EXPECT_CHILD(rw != MAP_FAILED, 28);
    errno = 0;
    EXPECT_CHILD(mprotect(rw, 4096, PROT_READ | PROT_EXEC) == -1 && errno == EPERM, 29);
    errno = 0;
    EXPECT_CHILD(dup(1) == -1, 30);
    errno = 0;
    EXPECT_CHILD(kill(getppid(), 0) == -1 && errno == EPERM, 31);

    // A second engine cannot load anything any more.
    Client c2;
    c2.hello();
    Response r = c2.call(MsgType::Load, Client::load_payload(model("tiny-f32.gguf"), 1, 0, 1));
    EXPECT_CHILD(r.is_error() && r.error_code() == 7, 32);
    std::fflush(stderr);
    _exit(0);
}

}  // namespace

TEST(linux_lockdown) {
    const auto x = random_hidden(6, 64, 21);
    std::vector<float> expected;
    {
        Client c;
        c.hello();
        c.load(model("tiny-f32.gguf"), 1, 0, 4);
        c.open(sid(1), 64);
        expected = c.forward(sid(1), 0, x);
    }
    std::fflush(stdout);
    const pid_t pid = fork();
    CHECK(pid >= 0);
    if (pid == 0) {
        try {
            run_child(x, expected);
        } catch (const std::exception& e) {
            std::fprintf(stderr, "child exception: %s\n", e.what());
            _exit(99);
        }
        _exit(98);
    }
    int status = 0;
    CHECK(waitpid(pid, &status, 0) == pid);
    CHECK_MSG(WIFEXITED(status), "child killed by signal " + std::to_string(WTERMSIG(status)));
    CHECK_MSG(WEXITSTATUS(status) == 0, "child check " + std::to_string(WEXITSTATUS(status)));
}

int main(int argc, char** argv) { return cstest::run_all(argc, argv); }
