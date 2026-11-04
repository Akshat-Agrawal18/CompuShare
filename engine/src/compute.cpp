#include "compute.hpp"

#include <thread>

#include "log.hpp"
#include "model.hpp"

namespace cs {

using proto::ErrorCode;

std::vector<std::string> available_devices() {
    std::vector<std::string> out;
    for (size_t i = 0; i < ggml_backend_dev_count(); ++i) {
        out.emplace_back(ggml_backend_dev_name(ggml_backend_dev_get(i)));
    }
    return out;
}

Compute::Compute(int n_threads, size_t max_graph_nodes, bool cpu_only)
    : n_threads_(n_threads), max_nodes_(max_graph_nodes) {
    if (n_threads_ <= 0) {
        const unsigned hc = std::thread::hardware_concurrency();
        n_threads_ = hc == 0 ? 4 : static_cast<int>(std::min(hc, 64u));
    }
    cpu_ = ggml_backend_init_by_type(GGML_BACKEND_DEVICE_TYPE_CPU, nullptr);
    if (cpu_ == nullptr) fail(ErrorCode::Internal, "cannot initialise the CPU backend");
    ggml_backend_cpu_set_n_threads(cpu_, n_threads_);

    primary_ = cpu_;
    ggml_backend_dev_t gpu =
        cpu_only ? nullptr : ggml_backend_dev_by_type(GGML_BACKEND_DEVICE_TYPE_GPU);
    if (gpu != nullptr) {
        primary_ = ggml_backend_dev_init(gpu, nullptr);
        if (primary_ == nullptr) {
            CS_LOG_WARN("cannot initialise %s, using CPU", ggml_backend_dev_name(gpu));
            primary_ = cpu_;
        }
    }
    std::vector<ggml_backend_t> backends;
    if (primary_ != cpu_) backends.push_back(primary_);
    backends.push_back(cpu_);
    sched_ = ggml_backend_sched_new(backends.data(), nullptr, static_cast<int>(backends.size()),
                                    max_nodes_, false, true);
    if (sched_ == nullptr) fail(ErrorCode::Internal, "cannot create backend scheduler");
    meta_.resize(ggml_tensor_overhead() * max_nodes_ + ggml_graph_overhead_custom(max_nodes_, false));
    CS_LOG_INFO("compute on %s, %d CPU threads", primary_name(), n_threads_);
}

Compute::~Compute() {
    if (sched_ != nullptr) ggml_backend_sched_free(sched_);
    if (primary_ != nullptr && primary_ != cpu_) ggml_backend_free(primary_);
    if (cpu_ != nullptr) ggml_backend_free(cpu_);
    if (threadpool_ != nullptr) ggml_threadpool_free(threadpool_);
}

ggml_backend_buffer_type_t Compute::weight_buffer_type() const {
    return ggml_backend_get_default_buffer_type(primary_);
}

const char* Compute::primary_name() const { return ggml_backend_name(primary_); }

void Compute::start_threads() {
    if (threadpool_ != nullptr) return;
    ggml_threadpool_params p = ggml_threadpool_params_default(n_threads_);
    threadpool_ = ggml_threadpool_new(&p);
    if (threadpool_ == nullptr) fail(ErrorCode::Internal, "cannot create the thread pool");
    ggml_backend_cpu_set_threadpool(cpu_, threadpool_);
}

Compute::Graph Compute::begin_graph() {
    ggml_init_params p{};
    p.mem_size = meta_.size();
    p.mem_buffer = meta_.data();
    p.no_alloc = true;
    Graph g;
    g.ctx = ggml_init(p);
    if (g.ctx == nullptr) fail(ErrorCode::Internal, "ggml_init failed");
    g.gf = ggml_new_graph_custom(g.ctx, max_nodes_, false);
    return g;
}

void Compute::run(Graph& g, const std::function<void()>& set_inputs) {
    start_threads();  // lazily, so that under --sandbox workers start after lockdown
    ggml_backend_sched_reset(sched_);
    if (!ggml_backend_sched_alloc_graph(sched_, g.gf)) {
        fail(ErrorCode::Budget, "cannot allocate compute buffers");
    }
    set_inputs();
    const ggml_status st = ggml_backend_sched_graph_compute(sched_, g.gf);
    if (st != GGML_STATUS_SUCCESS) {
        fail(ErrorCode::Internal, std::string("graph compute failed: ") + ggml_status_to_string(st));
    }
}

void Compute::end_graph(Graph& g) {
    if (g.ctx != nullptr) ggml_free(g.ctx);
    g.ctx = nullptr;
    g.gf = nullptr;
}

}  // namespace cs
