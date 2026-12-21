#include "engine.hpp"

#include <algorithm>
#include <cmath>
#include <limits>
#include <mutex>
#include <new>
#include <set>

#include "blocks.hpp"
#include "compute.hpp"
#include "cs_build_info.hpp"
#include "head.hpp"
#include "llama.h"
#include "log.hpp"
#include "model.hpp"

namespace cs {

using proto::ErrorCode;
namespace P = proto;

Engine::Engine(uint32_t max_frame, bool cpu_only) : max_frame_(max_frame), cpu_only_(cpu_only) {
    static std::once_flag once;
    std::call_once(once, [] { llama_backend_init(); });
}

Engine::~Engine() {
    blocks_.reset();
    head_.reset();
    vocab_.reset();
    compute_.reset();
}

bool Engine::uses_gpu() const { return compute_ != nullptr && !compute_->primary_is_cpu(); }

Engine::Outcome Engine::handle(const P::Header& h, std::span<const uint8_t> payload) {
    Outcome out;
    try {
        P::ParseResult pr = P::parse_request(h.type, payload);
        if (auto* e = std::get_if<P::ParseError>(&pr)) {
            fail(e->code, e->message);
        }
        out.response = dispatch(h.request_id, std::get<P::Request>(pr), out);
    } catch (const Failure& f) {
        out = Outcome{};
        out.is_error = true;
        out.response = P::encode_error(h.request_id, f.code, f.what());
    } catch (const std::bad_alloc&) {
        out = Outcome{};
        out.is_error = true;
        out.response = P::encode_error(h.request_id, ErrorCode::Budget, "out of memory");
    } catch (const std::exception& e) {
        out = Outcome{};
        out.is_error = true;
        out.response = P::encode_error(h.request_id, ErrorCode::Internal, e.what());
    }
    if (out.is_error) {
        CS_LOG_DEBUG("request %llu (type %u) failed", static_cast<unsigned long long>(h.request_id),
                     static_cast<unsigned>(h.type));
    } else {
        ++served_;
    }
    return out;
}

namespace {

// Results must be finite (and, for f16 replies, representable) so the host
// never receives values the protocol forbids. Overflow can only come from
// extreme (but finite) inputs, so this is BAD_ARG.
void check_finite(const std::vector<float>& v, bool f16) {
    const float lim = f16 ? 65504.0f : std::numeric_limits<float>::max();
    for (float x : v) {
        if (!(std::fabs(x) <= lim)) fail(ErrorCode::BadArg, "result is not finite; input out of range");
    }
}

void check_response_size(uint64_t payload_bytes, uint32_t max_frame) {
    if (payload_bytes > max_frame) {
        fail(ErrorCode::Budget, "response of " + std::to_string(payload_bytes) +
                                    " bytes would exceed max-frame " + std::to_string(max_frame));
    }
}

}  // namespace

std::vector<uint8_t> Engine::dispatch(uint64_t id, const P::Request& req, Outcome& out) {
    // Ordering rules: HELLO first (once); LOAD once, after HELLO; STATS and
    // SHUTDOWN at any time.
    if (std::holds_alternative<P::StatsReq>(req)) {
        const uint32_t sessions = blocks_ ? blocks_->n_sessions() : 0;
        const uint64_t used = blocks_ ? blocks_->kv_bytes_used() : 0;
        const uint64_t budget = blocks_ ? blocks_->limits().kv_budget_bytes : 0;
        return P::encode_stats_ok(id, sessions, used, budget, served_);
    }
    if (std::holds_alternative<P::ShutdownReq>(req)) {
        out.shutdown = true;
        return P::encode_ok(id);
    }
    if (std::holds_alternative<P::HelloReq>(req)) {
        if (hello_) fail(ErrorCode::BadState, "HELLO already received");
        hello_ = true;
        const auto devices = available_devices();
        return P::encode_hello_ok(id, CS_ENGINE_VERSION, CS_LLAMA_CPP_VERSION, devices);
    }
    if (!hello_) fail(ErrorCode::BadState, "HELLO must be the first request");

    if (const auto* q = std::get_if<P::LoadReq>(&req)) {
        if (loaded_) fail(ErrorCode::BadState, "a model is already loaded");
        if (q->n_threads > GGML_MAX_N_THREADS) {
            fail(ErrorCode::BadArg, "n_threads must be <= " + std::to_string(GGML_MAX_N_THREADS));
        }
        const bool blocks = q->mode == 1;
        if (blocks) {
            if (q->n_ctx_max == 0) fail(ErrorCode::BadArg, "n_ctx_max must be >= 1");
            if (q->max_sessions == 0) fail(ErrorCode::BadArg, "max_sessions must be >= 1");
        }
        auto file = GgufFile::open(q->model_path);
        auto hp = std::make_unique<HParams>(read_hparams(*file));
        if (blocks && !(q->layer_start < q->layer_end && q->layer_end <= hp->n_layer)) {
            fail(ErrorCode::BadArg, "layer range [" + std::to_string(q->layer_start) + ", " +
                                        std::to_string(q->layer_end) + ") invalid for a " +
                                        std::to_string(hp->n_layer) + "-layer model");
        }
        auto vocab = std::make_unique<Vocab>(q->model_path);
        if (vocab->n_tokens() < 0 || static_cast<uint32_t>(vocab->n_tokens()) != hp->n_vocab) {
            fail(ErrorCode::Io, "tokenizer size does not match the vocabulary");
        }
        const uint32_t n_local = blocks ? q->layer_end - q->layer_start : 0;
        const size_t nodes =
            blocks ? BlocksModel::graph_nodes_for(n_local) : HeadModel::kGraphNodes;
        auto compute = std::make_unique<Compute>(static_cast<int>(q->n_threads), nodes, cpu_only_);
        std::unique_ptr<HeadModel> head;
        std::unique_ptr<BlocksModel> bm;
        uint64_t weights = 0;
        if (blocks) {
            BlocksLimits lim{q->n_ctx_max, q->max_sessions, q->kv_budget_bytes};
            bm = std::make_unique<BlocksModel>(*file, *hp, q->layer_start, q->layer_end, lim,
                                               *compute);
            weights = bm->weights_bytes();
        } else {
            head = std::make_unique<HeadModel>(*file, *hp, *compute);
            weights = head->weights_bytes();
        }
        P::LoadOkInfo info;
        info.arch = hp->arch_name;
        info.n_layer = hp->n_layer;
        info.n_embd = hp->n_embd;
        info.n_head = hp->n_head;
        info.n_head_kv = hp->n_head_kv;
        info.n_ff = hp->n_ff;
        info.n_vocab = hp->n_vocab;
        info.n_ctx_train = hp->n_ctx_train;
        info.bos = vocab->bos();
        info.eos = vocab->eos();
        info.weights_bytes = weights;

        compute_ = std::move(compute);
        hp_ = std::move(hp);
        vocab_ = std::move(vocab);
        head_ = std::move(head);
        blocks_ = std::move(bm);
        mode_ = blocks ? Mode::Blocks : Mode::Head;
        loaded_ = true;
        out.loaded = true;
        CS_LOG_INFO("loaded %s %s, layers [%u, %u) of %u", info.arch.c_str(),
                    blocks ? "blocks" : "head", blocks ? q->layer_start : 0,
                    blocks ? q->layer_end : 0, info.n_layer);
        return P::encode_load_ok(id, info);
    }

    if (!loaded_) fail(ErrorCode::BadState, "no model loaded");
    const auto need = [&](Mode m, const char* what) {
        if (mode_ != m) {
            fail(ErrorCode::NotSupported,
                 std::string(what) + " is not available in " +
                     (mode_ == Mode::Head ? "head" : "blocks") + " mode");
        }
    };

    if (const auto* q = std::get_if<P::TokenizeReq>(&req)) {
        need(Mode::Head, "TOKENIZE");
        const auto toks = vocab_->tokenize(q->text, q->add_bos, q->parse_special);
        check_response_size(4 + uint64_t(toks.size()) * 4, max_frame_);
        return P::encode_tokens(id, toks);
    }
    if (const auto* q = std::get_if<P::DetokenizeReq>(&req)) {
        need(Mode::Head, "DETOKENIZE");
        for (int32_t t : q->tokens) {
            if (t < 0 || static_cast<uint32_t>(t) >= hp_->n_vocab) {
                fail(ErrorCode::BadArg, "token id " + std::to_string(t) + " out of range");
            }
        }
        const std::string text = vocab_->detokenize(q->tokens);
        check_response_size(4 + uint64_t(text.size()), max_frame_);
        return P::encode_text(id, text);
    }
    if (const auto* q = std::get_if<P::EmbedReq>(&req)) {
        need(Mode::Head, "EMBED");
        for (int32_t t : q->tokens) {
            if (t < 0 || static_cast<uint32_t>(t) >= hp_->n_vocab) {
                fail(ErrorCode::BadArg, "token id " + std::to_string(t) + " out of range");
            }
        }
        const auto n = static_cast<uint32_t>(q->tokens.size());
        check_response_size(P::tensor_payload_size(P::DType::F32, n, hp_->n_embd), max_frame_);
        std::vector<float> emb(size_t(n) * hp_->n_embd);
        head_->embed(q->tokens, emb.data());
        check_finite(emb, false);
        return P::encode_tensor(id, P::DType::F32, n, hp_->n_embd, emb.data());
    }
    if (const auto* q = std::get_if<P::LogitsReq>(&req)) {
        need(Mode::Head, "LOGITS");
        const P::TensorView& t = q->tensor;
        if (t.n_embd != hp_->n_embd) {
            fail(ErrorCode::BadArg, "tensor n_embd " + std::to_string(t.n_embd) +
                                        " != model n_embd " + std::to_string(hp_->n_embd));
        }
        const uint32_t n_rows = q->only_last ? 1 : t.n_tokens;
        check_response_size(P::logits_payload_size(n_rows, hp_->n_vocab), max_frame_);
        std::vector<float> in(t.n_elements());
        t.to_f32(in.data());
        const float* rows = in.data() + size_t(t.n_tokens - n_rows) * hp_->n_embd;
        std::vector<float> logits(size_t(n_rows) * hp_->n_vocab);
        head_->logits(rows, n_rows, logits.data());
        check_finite(logits, false);
        return P::encode_logits_ok(id, n_rows, hp_->n_vocab, logits.data());
    }
    if (const auto* q = std::get_if<P::OpenSessionReq>(&req)) {
        need(Mode::Blocks, "OPEN_SESSION");
        blocks_->open_session(q->session, q->n_ctx);
        return P::encode_ok(id);
    }
    if (const auto* q = std::get_if<P::OpenSessionRangeReq>(&req)) {
        need(Mode::Blocks, "OPEN_SESSION_RANGE");
        blocks_->open_session(q->session, q->n_ctx, q->layer_start, q->layer_end);
        return P::encode_ok(id);
    }
    if (const auto* q = std::get_if<P::CloseSessionReq>(&req)) {
        need(Mode::Blocks, "CLOSE_SESSION");
        blocks_->close_session(q->session);
        return P::encode_ok(id);
    }
    if (const auto* q = std::get_if<P::ForwardReq>(&req)) {
        need(Mode::Blocks, "FORWARD");
        const P::TensorView& t = q->tensor;
        if (t.n_embd != hp_->n_embd) {
            fail(ErrorCode::BadArg, "tensor n_embd " + std::to_string(t.n_embd) +
                                        " != model n_embd " + std::to_string(hp_->n_embd));
        }
        std::vector<float> in(t.n_elements());
        t.to_f32(in.data());
        std::vector<float> res(t.n_elements());
        // The finiteness check runs inside forward, so a rejected step leaves
        // the session (length and KV cache) unchanged, as docs/engine-ipc.md
        // requires. The BAD_ARG it raises is a per-request error, not fatal.
        const bool f16 = t.dtype == P::DType::F16;
        blocks_->forward(q->session, q->pos, in.data(), t.n_tokens, res.data(),
                         [&] { check_finite(res, f16); });
        return P::encode_tensor(id, t.dtype, t.n_tokens, t.n_embd, res.data());
    }
    if (const auto* q = std::get_if<P::ForwardBatchReq>(&req)) {
        need(Mode::Blocks, "FORWARD_BATCH");
        const size_t n = q->entries.size();
        // Worst case: every entry succeeds, or fails with the longest message.
        uint64_t bytes = 4;
        for (const auto& e : q->entries) {
            const P::TensorView& t = e.tensor;
            bytes += 4 + std::max<uint64_t>(P::tensor_payload_size(t.dtype, t.n_tokens, t.n_embd),
                                            4 + P::kMaxErrorMessage);
        }
        check_response_size(bytes, max_frame_);
        std::vector<P::BatchResult> res(n);
        std::vector<std::vector<float>> ins(n);
        std::vector<BlocksModel::BatchItem> items(n);
        std::set<P::SessionId> seen;
        for (size_t i = 0; i < n; ++i) {
            const P::ForwardReq& e = q->entries[i];
            const P::TensorView& t = e.tensor;
            P::BatchResult& r = res[i];
            BlocksModel::BatchItem& it = items[i];
            r.dtype = t.dtype;
            r.n_tokens = t.n_tokens;
            r.n_embd = t.n_embd;
            if (t.n_embd != hp_->n_embd) {
                it.code = static_cast<uint32_t>(ErrorCode::BadArg);
                it.message = "tensor n_embd " + std::to_string(t.n_embd) + " != model n_embd " +
                             std::to_string(hp_->n_embd);
                continue;
            }
            if (!seen.insert(e.session).second) {
                it.code = static_cast<uint32_t>(ErrorCode::BadArg);
                it.message = "session appears more than once in the batch";
                continue;
            }
            ins[i].resize(t.n_elements());
            t.to_f32(ins[i].data());
            r.data.resize(t.n_elements());
            it.id = e.session;
            it.pos = e.pos;
            it.in = ins[i].data();
            it.n_tokens = t.n_tokens;
            it.out = r.data.data();
            const bool f16 = t.dtype == P::DType::F16;
            it.validate = [&r, f16] { check_finite(r.data, f16); };
        }
        blocks_->forward_batch(items);
        for (size_t i = 0; i < n; ++i) {
            if (items[i].code == 0) continue;
            res[i].code = static_cast<ErrorCode>(items[i].code);
            res[i].message = std::move(items[i].message);
            res[i].data.clear();
        }
        return P::encode_tensor_batch(id, res);
    }
    fail(ErrorCode::NotSupported, "unhandled request");
}

}  // namespace cs
