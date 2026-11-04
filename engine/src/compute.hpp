// Backend setup and graph execution. One primary device (the first GPU when
// one is compiled in and present and `cpu_only` is false, else the CPU) plus
// the CPU as fallback, driven through ggml_backend_sched.
#pragma once

#include <cstddef>
#include <cstdint>
#include <functional>
#include <string>
#include <vector>

#include "ggml-backend.h"
#include "ggml-cpu.h"
#include "ggml.h"

namespace cs {

// Names of all devices ggml was built with ("CPU", "CUDA0", ...).
std::vector<std::string> available_devices();

class Compute {
public:
    Compute(int n_threads, size_t max_graph_nodes, bool cpu_only = false);
    ~Compute();
    Compute(const Compute&) = delete;
    Compute& operator=(const Compute&) = delete;

    ggml_backend_buffer_type_t weight_buffer_type() const;
    ggml_backend_buffer_type_t kv_buffer_type() const { return weight_buffer_type(); }
    const char* primary_name() const;
    bool primary_is_cpu() const { return primary_ == cpu_; }
    size_t max_nodes() const { return max_nodes_; }

    // Creates the persistent CPU thread pool. Called once, after the sandbox
    // lockdown so worker threads inherit it.
    void start_threads();

    // Graph construction scratch: a no_alloc context sized for max_nodes.
    struct Graph {
        ggml_context* ctx = nullptr;
        ggml_cgraph* gf = nullptr;
    };
    Graph begin_graph();
    // Allocates `g`, calls set_inputs (tensors are allocated, set their data
    // with ggml_backend_tensor_set), runs it. Throws Failure on error.
    void run(Graph& g, const std::function<void()>& set_inputs);
    void end_graph(Graph& g);

private:
    int n_threads_;
    size_t max_nodes_;
    ggml_backend_t cpu_ = nullptr;
    ggml_backend_t primary_ = nullptr;
    ggml_backend_sched_t sched_ = nullptr;
    ggml_threadpool* threadpool_ = nullptr;
    std::vector<uint8_t> meta_;
};

}  // namespace cs
