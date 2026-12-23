// In-process engine tests: state machine, load validation, split/slice
// equivalence, KV cache semantics, budgets and bad input.
#include <fstream>

#include "test_util.hpp"

using namespace cstest;

namespace {

constexpr float kTight = 1e-5f;
// For comparisons where one side ran the same rows through different CPU
// kernels (one row against several, sequential against batched). The KV cache
// is f16, so a difference in the last f32 bit can round a cached value the
// other way, and the output then moves by up to about 2e-3 (seen on Arm
// without i8mm, as on Apple M1). With an f32 cache the same comparisons agree
// to 3e-6. A wrong position or cache row is off by far more than this.
constexpr float kKvRounding = 4e-3f;

std::vector<float> run_blocks(const std::string& file, uint32_t ls, uint32_t le,
                              const std::vector<float>& x, uint32_t n_ctx = 256) {
    Client c;
    c.hello();
    c.load(file, 1, ls, le, n_ctx);
    c.open(sid(1), n_ctx);
    return c.forward(sid(1), 0, x);
}

uint32_t err_of(const Response& r) {
    CHECK_MSG(r.is_error(), "expected an error");
    return r.error_code();
}

void write_file(const std::string& path, const std::vector<char>& data) {
    std::ofstream f(path, std::ios::binary);
    f.write(data.data(), static_cast<std::streamsize>(data.size()));
}

std::vector<char> read_file(const std::string& path) {
    std::ifstream f(path, std::ios::binary);
    return std::vector<char>((std::istreambuf_iterator<char>(f)), std::istreambuf_iterator<char>());
}

}  // namespace

TEST(state_machine) {
    Client c;
    CHECK(err_of(c.call(MsgType::Load, Client::load_payload(model("tiny-f32.gguf"), 0, 0, 0))) == 2);
    Payload fw;
    fw.session(sid(1)).u32(0).tensor_f32({0.0f}, 1, 1);
    CHECK(err_of(c.call(MsgType::Forward, fw)) == 2);
    CHECK(!c.call(MsgType::Stats).is_error());  // STATS allowed any time
    c.hello();
    CHECK(err_of(c.call(MsgType::Hello)) == 2);
    CHECK(err_of(c.call(MsgType::Forward, fw)) == 2);  // before LOAD
    // failed LOAD does not count; a later LOAD succeeds
    CHECK(err_of(c.call(MsgType::Load, Client::load_payload("/nonexistent.gguf", 1, 0, 1))) == 7);
    c.load(model("tiny-f32.gguf"), 1, 0, 4);
    CHECK(err_of(c.call(MsgType::Load, Client::load_payload(model("tiny-f32.gguf"), 1, 0, 4))) == 2);
    CHECK(err_of(c.call_raw(14, {})) == 4);  // unknown type
    CHECK(err_of(c.call_raw(2, {})) == 4);   // response type sent to engine
    Response r = c.call(MsgType::Shutdown);
    CHECK(r.type == static_cast<uint16_t>(MsgType::Ok) && c.last_shutdown());
}

TEST(hello_ok_payload) {
    Client c;
    Response r = c.ok(MsgType::Hello, Payload{}, MsgType::HelloOk);
    CHECK(r.at<uint16_t>(0) == 1);
    size_t off = 2;
    for (int i = 0; i < 2; ++i) off += 4 + r.at<uint32_t>(off);
    const uint32_t nb = r.at<uint32_t>(off);
    CHECK(nb >= 1);
    off += 4;
    bool cpu = false;
    for (uint32_t i = 0; i < nb; ++i) {
        const uint32_t n = r.at<uint32_t>(off);
        cpu |= std::string(reinterpret_cast<const char*>(r.payload.data() + off + 4), n) == "CPU";
        off += 4 + n;
    }
    CHECK(cpu && off == r.payload.size());
}

TEST(load_ok_fields) {
    Client c;
    c.hello();
    Response r = c.ok(MsgType::Load, Client::load_payload(model("tiny-f32.gguf"), 1, 1, 3),
                      MsgType::LoadOk);
    const uint32_t n = r.at<uint32_t>(0);
    CHECK(std::string(reinterpret_cast<const char*>(r.payload.data() + 4), n) == "llama");
    size_t o = 4 + n;
    CHECK(r.at<uint32_t>(o) == 4);         // n_layer (whole model)
    CHECK(r.at<uint32_t>(o + 4) == 64);    // n_embd
    CHECK(r.at<uint32_t>(o + 8) == 4);     // n_head
    CHECK(r.at<uint32_t>(o + 12) == 2);    // n_head_kv
    CHECK(r.at<uint32_t>(o + 16) == 128);  // n_ff
    CHECK(r.at<uint32_t>(o + 24) == 256);  // n_ctx_train
    CHECK(r.at<int32_t>(o + 28) == 1);     // bos
    CHECK(r.at<int32_t>(o + 32) == 2);     // eos
    CHECK(r.at<uint64_t>(o + 36) > 0);     // weights_bytes
    CHECK(r.payload.size() == o + 44);
}

TEST(load_errors) {
    auto load_err = [](const std::string& path, uint8_t mode, uint32_t ls, uint32_t le,
                       uint32_t n_ctx_max = 64, uint32_t max_sessions = 4) {
        Client c;
        c.hello();
        return err_of(c.call(MsgType::Load,
                             Client::load_payload(path, mode, ls, le, n_ctx_max, max_sessions)));
    };
    const std::string tmp = models_dir() + "/tmp-";
    CHECK(load_err("/does/not/exist.gguf", 1, 0, 1) == 7);
    write_file(tmp + "garbage.gguf", std::vector<char>(4096, 'x'));
    CHECK(load_err(tmp + "garbage.gguf", 1, 0, 1) == 7);
    auto full = read_file(model("tiny-f32.gguf"));
    write_file(tmp + "trunc.gguf", std::vector<char>(full.begin(), full.end() - 1000));
    CHECK(load_err(tmp + "trunc.gguf", 1, 0, 4) == 7);
    CHECK(load_err(model("bad-arch.gguf"), 1, 0, 1) == 4);
    CHECK(load_err(model("bad-shape.gguf"), 1, 0, 1) == 7);
    CHECK(load_err(model("tiny-f32.gguf"), 1, 0, 5) == 3);  // past n_layer
    CHECK(load_err(model("tiny-f32.gguf"), 1, 2, 2) == 3);  // empty range
    CHECK(load_err(model("tiny-f32.gguf"), 1, 0, 1, 0) == 3);     // n_ctx_max 0
    CHECK(load_err(model("tiny-f32.gguf"), 1, 0, 1, 64, 0) == 3);  // max_sessions 0
    // slice without the requested layers / head tensors
    CHECK(load_err(model("tiny-f32.blk0-2.gguf"), 1, 2, 4) == 7);
    CHECK(load_err(model("tiny-f32.blk0-2.gguf"), 0, 0, 0) == 7);
    CHECK(load_err(model("tiny-f32.head.gguf"), 1, 0, 1) == 7);
    {
        Client c;
        c.hello();
        Payload p = Client::load_payload(model("tiny-f32.gguf"), 1, 0, 1, 64, 1, 1 << 20, 100000);
        CHECK(err_of(c.call(MsgType::Load, p)) == 3);  // n_threads too large
    }
}

TEST(mode_mismatch) {
    Client h;
    h.hello();
    h.load(model("tiny-f32.head.gguf"), 0);
    Payload o;
    o.session(sid(1)).u32(8);
    CHECK(err_of(h.call(MsgType::OpenSession, o)) == 4);
    Client b;
    b.hello();
    b.load(model("tiny-f32.blk0-2.gguf"), 1, 0, 2);
    Payload t;
    t.u8(0).u8(0).u8(0).u8(0).str("hi");
    CHECK(err_of(b.call(MsgType::Tokenize, t)) == 4);
    Payload e;
    e.u32(1).i32(1);
    CHECK(err_of(b.call(MsgType::Embed, e)) == 4);
}

TEST(split_equals_whole) {
    for (const char* name : {"tiny-f32", "tiny-q8_0", "tiny-qwen2-f32", "tiny-llama3-f32"}) {
        const std::string f = model(std::string(name) + ".gguf");
        const auto x = random_hidden(13, 64, 5);
        const auto whole = run_blocks(f, 0, 4, x);
        const auto a = run_blocks(f, 0, 2, x);
        const auto split = run_blocks(f, 2, 4, a);
        CHECK_MSG(max_abs_diff(whole, split) <= kTight * max_abs(whole), name);
        // three stages
        const auto s1 = run_blocks(f, 0, 1, x);
        const auto s2 = run_blocks(f, 1, 3, s1);
        const auto s3 = run_blocks(f, 3, 4, s2);
        CHECK_MSG(max_abs_diff(whole, s3) <= kTight * max_abs(whole), name);
    }
}

TEST(slices_equal_full_file) {
    for (const char* name : {"tiny-f32", "tiny-q8_0", "tiny-llama3-f32"}) {
        const std::string base = model(name);
        const auto x = random_hidden(9, 64, 6);
        const auto a_full = run_blocks(base + ".gguf", 0, 2, x);
        const auto a_slice = run_blocks(base + ".blk0-2.gguf", 0, 2, x);
        CHECK_MSG(max_abs_diff(a_full, a_slice) == 0.0f, name);
        const auto b_slice = run_blocks(base + ".blk2-4.gguf", 2, 4, a_slice);
        const auto whole = run_blocks(base + ".gguf", 0, 4, x);
        CHECK_MSG(max_abs_diff(whole, b_slice) <= kTight * max_abs(whole), name);
        // head slice gives the same logits as the full file
        Client h1, h2;
        h1.hello();
        h2.hello();
        h1.load(base + ".gguf", 0);
        h2.load(base + ".head.gguf", 0);
        CHECK(max_abs_diff(h1.logits(whole), h2.logits(whole)) == 0.0f);
        CHECK(max_abs_diff(h1.embed({1, 5, 77}), h2.embed({1, 5, 77})) == 0.0f);
    }
}

TEST(incremental_equals_full) {
    for (const char* name : {"tiny-f32", "tiny-mha-f32", "tiny-qwen2-f32", "tiny-yarn-f32"}) {
        const std::string f = model(std::string(name) + ".gguf");
        const uint32_t E = 64, N = 14;
        const auto x = random_hidden(N, E, 7);
        const auto full = run_blocks(f, 0, 4, x);
        Client c;
        c.hello();
        c.load(f, 1, 0, 4);
        c.open(sid(9), 64);
        std::vector<float> inc = c.forward(sid(9), 0, rows(x, E, 0, 5));
        for (uint32_t t = 5; t < N; ++t) {
            const auto y = c.forward(sid(9), t, rows(x, E, t, 1));
            inc.insert(inc.end(), y.begin(), y.end());
        }
        std::printf("    %s incremental max diff %g / %g\n", name, double(max_abs_diff(full, inc)), double(max_abs(full)));
        CHECK_MSG(max_abs_diff(full, inc) <= kKvRounding * max_abs(full), name);
    }
}

TEST(truncation_and_regeneration) {
    const std::string f = model("tiny-f32.gguf");
    const uint32_t E = 64;
    const auto a = random_hidden(10, E, 8);
    const auto b = random_hidden(4, E, 9);
    Client c;
    c.hello();
    c.load(f, 1, 0, 4);
    c.open(sid(2), 32);
    c.forward(sid(2), 0, a);
    // regenerate from position 6 with different rows
    const auto y = c.forward(sid(2), 6, b);
    std::vector<float> ref_in = rows(a, E, 0, 6);
    ref_in.insert(ref_in.end(), b.begin(), b.end());
    const auto ref = run_blocks(f, 0, 4, ref_in, 32);
    CHECK(max_abs_diff(y, rows(ref, E, 6, 4)) <= kKvRounding * max_abs(ref));
    // pos 0 replays from scratch (failover replay)
    const auto again = c.forward(sid(2), 0, ref_in);
    CHECK(max_abs_diff(again, ref) <= kTight * max_abs(ref));
    // length is now 10: pos 11 is past the end
    CHECK(err_of(c.forward_raw(sid(2), 11, rows(a, E, 0, 1))) == 3);
    // pos 10 is a plain append
    CHECK(!c.forward_raw(sid(2), 10, rows(a, E, 0, 1)).is_error());
    // context overflow: length 11, n_ctx 32
    CHECK(err_of(c.forward_raw(sid(2), 11, random_hidden(22, E, 1))) == 5);
    // the rejected request left length at 11: appending at 11 still works
    const auto exact = c.forward(sid(2), 11, random_hidden(21, E, 2));  // fills to 32
    CHECK(exact.size() == 21u * E);
    CHECK(err_of(c.forward_raw(sid(2), 32, rows(a, E, 0, 1))) == 5);
}

TEST(sessions_and_budget) {
    const std::string f = model("tiny-f32.gguf");
    // KV bytes per session = n_local * 2 (K,V) * n_ctx * n_embd_kv(32) * 2 bytes
    const uint64_t per = 4ull * 2 * 64 * 32 * 2;
    Client c;
    c.hello();
    c.load(f, 1, 0, 4, 128, 2, 2 * per + per / 2);
    c.open(sid(1), 64);
    Payload dup;
    dup.session(sid(1)).u32(64);
    CHECK(err_of(c.call(MsgType::OpenSession, dup)) == 2);
    Payload big;
    big.session(sid(2)).u32(128);  // needs 2*per; only 1.5*per left
    CHECK(err_of(c.call(MsgType::OpenSession, big)) == 5);
    Payload over_ctx;
    over_ctx.session(sid(2)).u32(129);
    CHECK(err_of(c.call(MsgType::OpenSession, over_ctx)) == 3);
    c.open(sid(2), 64);
    Payload third;
    third.session(sid(3)).u32(1);
    CHECK(err_of(c.call(MsgType::OpenSession, third)) == 5);  // max_sessions
    Response st = c.ok(MsgType::Stats, Payload{}, MsgType::StatsOk);
    CHECK(st.at<uint32_t>(0) == 2);
    CHECK(st.at<uint64_t>(4) == 2 * per);
    CHECK(st.at<uint64_t>(12) == 2 * per + per / 2);
    Payload cl;
    cl.session(sid(1));
    c.ok(MsgType::CloseSession, cl, MsgType::Ok);
    CHECK(err_of(c.call(MsgType::CloseSession, cl)) == 2);
    c.open(sid(3), 1);
    st = c.ok(MsgType::Stats, Payload{}, MsgType::StatsOk);
    CHECK(st.at<uint32_t>(0) == 2);
    CHECK(st.at<uint64_t>(4) == per + per / 64);
    // forward on a closed session
    CHECK(err_of(c.forward_raw(sid(1), 0, random_hidden(1, 64, 1))) == 2);
}

TEST(bad_inputs) {
    Client c;
    c.hello();
    c.load(model("tiny-f32.gguf"), 1, 0, 2);
    c.open(sid(1), 16);
    Payload wrong_embd;
    wrong_embd.session(sid(1)).u32(0).tensor_f32(std::vector<float>(32, 0.1f), 1, 32);
    CHECK(err_of(c.call(MsgType::Forward, wrong_embd)) == 3);
    std::vector<float> nan(64, 0.0f);
    nan[3] = std::nanf("");
    CHECK(err_of(c.forward_raw(sid(1), 0, nan)) == 3);
    Payload trailing = Payload{}.session(sid(1)).u32(0).tensor_f32(std::vector<float>(64, 0), 1, 64);
    trailing.u8(0);
    CHECK(err_of(c.call(MsgType::Forward, trailing)) == 3);
    // the session is still usable
    CHECK(!c.forward_raw(sid(1), 0, random_hidden(2, 64, 3)).is_error());

    Client h;
    h.hello();
    h.load(model("tiny-f32.head.gguf"), 0);
    Payload e;
    e.u32(2).i32(1).i32(static_cast<int32_t>(h.n_vocab()));
    CHECK(err_of(h.call(MsgType::Embed, e)) == 3);
    Payload neg;
    neg.u32(1).i32(-1);
    CHECK(err_of(h.call(MsgType::Detokenize, neg)) == 3);
    Payload lg;
    lg.u8(0).u8(0).u8(0).u8(0).tensor_f32(std::vector<float>(10, 0), 1, 10);
    CHECK(err_of(h.call(MsgType::Logits, lg)) == 3);
}

TEST(f16_tensors) {
    const std::string f = model("tiny-f32.gguf");
    auto x = random_hidden(5, 64, 4);
    for (float& v : x) v = cs::proto::f16_to_f32(cs::proto::f32_to_f16(v));  // exact in f16
    Client c;
    c.hello();
    c.load(f, 1, 0, 4);
    c.open(sid(1), 16);
    c.open(sid(2), 16);
    Response r = c.forward_raw(sid(1), 0, x, true);
    CHECK(!r.is_error() && r.payload.at(0) == 1);  // f16 in -> f16 out
    const auto y16 = Client::tensor_of(r);
    const auto y32 = c.forward(sid(2), 0, x);
    CHECK(max_abs_diff(y16, y32) <= 2e-3f * max_abs(y32));
}

// A FORWARD whose result is out of range is rejected with BAD_ARG and must
// leave the session exactly as it was (docs/engine-ipc.md): same length, and
// the KV cells it wrote restored, both when appending and when regenerating
// over accepted cells. The error is per request: the engine keeps working.
TEST(rejected_forward_leaves_session_unchanged) {
    const std::string f = model("tiny-f32.gguf");
    const uint32_t E = 64;
    const auto a = random_hidden(4, E, 31);
    const auto b = random_hidden(3, E, 32);
    std::vector<float> ab = a;
    ab.insert(ab.end(), b.begin(), b.end());
    const auto ref = run_blocks(f, 0, 4, ab, 32);
    // 65504 is the largest f16; adding the attention and FFN outputs to it
    // in the residual stream overflows the f16 result.
    const std::vector<float> huge(size_t(3) * E, 65504.0f);

    Client c;
    c.hello();
    c.load(f, 1, 0, 4);
    for (const uint32_t bad_pos : {4u, 2u}) {  // append, then regenerate over cells 2..3
        const auto s = sid(static_cast<uint8_t>(10 + bad_pos));
        c.open(s, 32);
        c.forward(s, 0, a);
        Response r = c.forward_raw(s, bad_pos, huge, true);
        CHECK_MSG(err_of(r) == 3, r.error_message());
        CHECK(r.error_message().find("not finite") != std::string::npos);
        // Length is still 4: pos 5 is past the end, pos 4 appends.
        CHECK(err_of(c.forward_raw(s, 5, rows(b, E, 0, 1))) == 3);
        const auto y = c.forward(s, 4, b);
        // Same cache contents as a session that never saw the bad request.
        CHECK_MSG(max_abs_diff(y, rows(ref, E, 4, 3)) <= kTight * max_abs(ref),
                  "bad_pos " + std::to_string(bad_pos));
    }
}

TEST(long_prefill_is_chunked) {
    const std::string f = model("tiny-f32.gguf");
    const uint32_t E = 64, N = 1100;
    const auto x = random_hidden(N, E, 10);
    const auto once = run_blocks(f, 0, 4, x, 1200);
    Client c;
    c.hello();
    c.load(f, 1, 0, 4, 1200);
    c.open(sid(1), 1200);
    auto y = c.forward(sid(1), 0, rows(x, E, 0, 700));
    const auto z = c.forward(sid(1), 700, rows(x, E, 700, N - 700));
    y.insert(y.end(), z.begin(), z.end());
    CHECK(max_abs_diff(once, y) <= kKvRounding * max_abs(once));
}

TEST(head_mode) {
    Client c;
    c.hello();
    c.load(model("tiny-f32.head.gguf"), 0);
    const auto ids = c.tokenize("hello world");
    CHECK(!ids.empty() && ids[0] == 1);
    const auto no_bos = c.tokenize("hello world", false);
    CHECK(no_bos.size() + 1 == ids.size());
    Payload d;
    d.u32(static_cast<uint32_t>(no_bos.size()));
    for (int32_t t : no_bos) d.i32(t);
    Response txt = c.ok(MsgType::Detokenize, d, MsgType::Text);
    const std::string s(reinterpret_cast<const char*>(txt.payload.data() + 4), txt.payload.size() - 4);
    CHECK_MSG(s == " hello world", s);
    // byte fallback for characters outside the vocab
    const auto uni = c.tokenize("\xe2\x82\xac", false);  // €
    CHECK(uni.size() >= 3);
    const auto emb = c.embed(ids);
    CHECK(emb.size() == ids.size() * 64);
    const auto all = c.logits(emb);
    const auto last = c.logits(emb, true);
    CHECK(all.size() == ids.size() * c.n_vocab() && last.size() == c.n_vocab());
    CHECK(max_abs_diff(rows(all, c.n_vocab(), ids.size() - 1, 1), last) <= 1e-6f * max_abs(last));
    // tied embeddings (no output.weight) load and work
    Client t;
    t.hello();
    t.load(model("tiny-llama3-f32.head.gguf"), 0);
    CHECK(t.logits(t.embed({1, 2, 3}), true).size() == t.n_vocab());
}

TEST(response_size_limited_by_max_frame) {
    Client c(4096);
    c.hello();
    c.load(model("tiny-f32.head.gguf"), 0);
    const auto x = random_hidden(10, 64, 1);
    Payload p;
    p.u8(0).u8(0).u8(0).u8(0).tensor_f32(x, 10, 64);
    CHECK(err_of(c.call(MsgType::Logits, p)) == 5);  // 10 * 448 * 4 > 4096
    CHECK(c.logits(rows(x, 64, 0, 10), true).size() == c.n_vocab());
}

TEST(quantized_models_load) {
    for (const char* name : {"tiny-q8_0", "tiny-f16", "tiny-q4_0", "wide-q4_k", "wide-q6_k"}) {
        const std::string f = model(std::string(name) + ".gguf");
        Client c;
        c.hello();
        const uint32_t E = c.load(f, 1, 0, 2);
        c.open(sid(1), 8);
        const auto y = c.forward(sid(1), 0, random_hidden(3, E, 2));
        CHECK_MSG(max_abs(y) > 0.0f && std::isfinite(max_abs(y)), name);
    }
}

// ------------------------------------------------------- FORWARD_BATCH --

namespace {

// Two engines with the same model: `seq` gets plain FORWARDs, `bat` the same
// steps with the concurrent ones batched.
struct Pair {
    Client seq, bat;
    uint32_t E = 0;
    explicit Pair(const std::string& f, uint32_t n_ctx_max = 256) {
        for (Client* c : {&seq, &bat}) {
            c->hello();
            E = c->load(f, 1, 0, 4, n_ctx_max, 32);
        }
    }
    void open(const cs::proto::SessionId& s, uint32_t n_ctx) {
        seq.open(s, n_ctx);
        bat.open(s, n_ctx);
    }
    void both(const cs::proto::SessionId& s, uint32_t pos, const std::vector<float>& x, bool f16 = false) {
        const auto a = seq.forward(s, pos, x, f16);
        const auto b = bat.forward(s, pos, x, f16);
        CHECK(max_abs_diff(a, b) == 0.0f);
    }
};

void check_close(const std::vector<float>& want, const std::vector<float>& got, const std::string& what) {
    const float d = max_abs_diff(want, got);
    std::printf("    %s: max diff %g / %g\n", what.c_str(), double(d), double(max_abs(want)));
    CHECK_MSG(d <= kKvRounding * std::max(1.0f, max_abs(want)), what);
}

}  // namespace

TEST(forward_batch_equals_sequential) {
    for (const char* name : {"tiny-f32", "tiny-qwen2-f32", "tiny-f16", "tiny-q8_0", "tiny-llama3-f32"}) {
        Pair p(model(std::string(name) + ".gguf"));
        const uint32_t E = p.E;
        // A: 5 rows then a decode row; B: 9 rows then 2 rows; C: fresh, a
        // 3-row prefill; D: 7 rows, then regenerate from position 4 (the
        // KV cache is truncated). E (f16): 6 rows then a decode row.
        p.open(sid(1), 64);
        p.open(sid(2), 64);
        p.open(sid(3), 64);
        p.open(sid(4), 64);
        p.open(sid(5), 64);
        p.both(sid(1), 0, random_hidden(5, E, 101));
        p.both(sid(2), 0, random_hidden(9, E, 102));
        p.both(sid(4), 0, random_hidden(7, E, 104));
        p.both(sid(5), 0, random_hidden(6, E, 105), true);
        std::vector<Client::BatchEntry> es = {
            {sid(1), 5, random_hidden(1, E, 201)},
            {sid(2), 9, random_hidden(2, E, 202)},
            {sid(3), 0, random_hidden(3, E, 203)},
            {sid(4), 4, random_hidden(2, E, 204)},
            {sid(5), 6, random_hidden(1, E, 205), true},
        };
        const auto got = p.bat.forward_batch(es);
        for (size_t i = 0; i < es.size(); ++i) {
            CHECK_MSG(got[i].code == 0, got[i].message);
            const auto want = p.seq.forward(es[i].s, es[i].pos, es[i].x, es[i].f16);
            check_close(want, got[i].y, std::string(name) + " entry " + std::to_string(i));
        }
        // The caches match too: one more step on every session.
        const uint32_t next[] = {6, 11, 3, 6, 7};
        for (size_t i = 0; i < es.size(); ++i) {
            const auto x = random_hidden(1, E, 300 + uint32_t(i));
            const auto a = p.seq.forward(es[i].s, next[i], x, es[i].f16);
            const auto b = p.bat.forward(es[i].s, next[i], x, es[i].f16);
            check_close(a, b, std::string(name) + " after, entry " + std::to_string(i));
        }
    }
}

// A session over part of the loaded layers gives exactly what an engine
// loaded with only those layers gives, alone and inside a batch, and
// chaining two parts of one engine equals the whole range.
TEST(layer_range_sessions) {
    for (const char* name : {"tiny-f32", "tiny-q8_0", "tiny-qwen2-f32"}) {
        const std::string f = model(std::string(name) + ".gguf");
        Client whole, part;
        whole.hello();
        part.hello();
        const uint32_t E = whole.load(f, 1, 0, 4);
        part.load(f, 1, 1, 3);
        part.open(sid(1), 64);
        whole.open_range(sid(1), 64, 1, 3);
        whole.open(sid(4), 64);

        // Prefill, a decode row, then regeneration from position 3.
        const std::vector<std::pair<uint32_t, uint32_t>> steps = {{0, 6}, {6, 1}, {3, 2}};
        uint32_t seed = 700;
        for (const auto& [pos, n] : steps) {
            const auto x = random_hidden(n, E, seed++);
            const auto want = part.forward(sid(1), pos, x);
            const auto got = whole.forward(sid(1), pos, x);
            check_close(want, got, std::string(name) + " layers 1..3 at " + std::to_string(pos));
        }

        // Chain 0..1 -> 1..3 -> 3..4 on fresh sessions against 0..4.
        whole.open_range(sid(5), 64, 0, 1);
        whole.open_range(sid(6), 64, 1, 3);
        whole.open_range(sid(7), 64, 3, 4);
        for (const auto& [pos, n] : steps) {
            const auto x = random_hidden(n, E, seed++);
            const auto full = whole.forward(sid(4), pos, x);
            const auto h1 = whole.forward(sid(5), pos, x);
            const auto h2 = whole.forward(sid(6), pos, h1);
            const auto h3 = whole.forward(sid(7), pos, h2);
            check_close(full, h3, std::string(name) + " chained parts at " + std::to_string(pos));
        }

        // One batch mixing sessions with different layers: each entry gets
        // what its own FORWARD gives.
        Client ref;
        ref.hello();
        ref.load(f, 1, 0, 4);
        ref.open_range(sid(5), 64, 0, 1);
        ref.open_range(sid(6), 64, 1, 3);
        ref.open_range(sid(7), 64, 3, 4);
        ref.open(sid(4), 64);
        Client bat;
        bat.hello();
        bat.load(f, 1, 0, 4);
        bat.open_range(sid(5), 64, 0, 1);
        bat.open_range(sid(6), 64, 1, 3);
        bat.open_range(sid(7), 64, 3, 4);
        bat.open(sid(4), 64);
        std::vector<Client::BatchEntry> es = {
            {sid(5), 0, random_hidden(3, E, 801)},
            {sid(6), 0, random_hidden(1, E, 802)},
            {sid(4), 0, random_hidden(2, E, 803)},
            {sid(7), 0, random_hidden(4, E, 804)},
        };
        const auto got = bat.forward_batch(es);
        for (size_t i = 0; i < es.size(); ++i) {
            CHECK_MSG(got[i].code == 0, got[i].message);
            const auto want = ref.forward(es[i].s, es[i].pos, es[i].x);
            check_close(want, got[i].y, std::string(name) + " mixed batch entry " + std::to_string(i));
        }
    }
}

TEST(layer_range_session_limits) {
    const std::string f = model("tiny-f32.gguf");
    // KV bytes per layer of a session = 2 (K,V) * n_ctx * n_embd_kv(32) * 2 bytes
    const uint64_t per_layer = 2ull * 64 * 32 * 2;
    Client c;
    c.hello();
    c.load(f, 1, 1, 4, 128, 8, 3 * per_layer);
    // Outside the loaded range, or empty.
    CHECK(err_of(c.call(MsgType::OpenSessionRange, Client::open_range_payload(sid(1), 64, 0, 2))) == 3);
    CHECK(err_of(c.call(MsgType::OpenSessionRange, Client::open_range_payload(sid(1), 64, 2, 5))) == 3);
    CHECK(err_of(c.call(MsgType::OpenSessionRange, Client::open_range_payload(sid(1), 64, 2, 2))) == 3);
    // A one-layer session reserves one layer of KV, not three.
    c.open_range(sid(1), 64, 1, 2);
    Response st = c.ok(MsgType::Stats, Payload{}, MsgType::StatsOk);
    CHECK(st.at<uint64_t>(4) == per_layer);
    c.open_range(sid(2), 64, 2, 4);
    st = c.ok(MsgType::Stats, Payload{}, MsgType::StatsOk);
    CHECK(st.at<uint64_t>(4) == 3 * per_layer);
    // The budget is spent.
    CHECK(err_of(c.call(MsgType::OpenSessionRange, Client::open_range_payload(sid(3), 64, 3, 4))) == 5);
    c.ok(MsgType::CloseSession, Payload().session(sid(1)), MsgType::Ok);
    c.open_range(sid(3), 64, 3, 4);
}

TEST(forward_batch_many_entries_and_long_rows) {
    // 20 sessions (more than one graph holds) plus a 600-row prefill
    // (longer than one ubatch) in one request.
    Pair p(model("tiny-f32.gguf"), 1024);
    const uint32_t E = p.E;
    std::vector<Client::BatchEntry> es;
    for (uint8_t i = 0; i < 20; ++i) {
        p.open(sid(uint8_t(10 + i)), 64);
        p.both(sid(uint8_t(10 + i)), 0, random_hidden(1 + i % 3, E, 400u + i));
        es.push_back({sid(uint8_t(10 + i)), 1u + i % 3, random_hidden(1, E, 500u + i)});
    }
    p.open(sid(99), 1024);
    es.insert(es.begin() + 7, Client::BatchEntry{sid(99), 0, random_hidden(600, E, 600)});
    const auto got = p.bat.forward_batch(es);
    for (size_t i = 0; i < es.size(); ++i) {
        CHECK_MSG(got[i].code == 0, got[i].message);
        const auto want = p.seq.forward(es[i].s, es[i].pos, es[i].x);
        check_close(want, got[i].y, "entry " + std::to_string(i));
    }
}

TEST(forward_batch_per_entry_errors) {
    Pair p(model("tiny-f32.gguf"));
    const uint32_t E = p.E;
    p.open(sid(1), 32);
    p.open(sid(2), 32);
    p.open(sid(3), 32);
    p.open(sid(4), 16);
    p.both(sid(1), 0, random_hidden(4, E, 1));
    p.both(sid(2), 0, random_hidden(4, E, 2));
    p.both(sid(3), 0, random_hidden(4, E, 3));
    p.both(sid(4), 0, random_hidden(4, E, 4));
    const std::vector<float> huge(size_t(2) * E, 65504.0f);
    std::vector<Client::BatchEntry> es = {
        {sid(1), 4, random_hidden(1, E, 11)},            // ok
        {sid(9), 0, random_hidden(1, E, 12)},            // unknown session
        {sid(2), 5, random_hidden(1, E, 13)},            // pos > len
        {sid(3), 2, huge, true},                          // non-finite result (regenerate)
        {sid(4), 4, random_hidden(13, E, 14)},           // n_ctx overflow
        {sid(1), 5, random_hidden(1, E, 15)},            // duplicate session
        {sid(2), 4, random_hidden(1, 32, 16), false, 32},  // wrong n_embd
    };
    const auto got = p.bat.forward_batch(es);
    const uint32_t want_code[] = {0, 2, 3, 3, 5, 3, 3};
    for (size_t i = 0; i < es.size(); ++i) {
        CHECK_MSG(got[i].code == want_code[i], "entry " + std::to_string(i) + ": " + got[i].message);
    }
    CHECK(got[3].message.find("not finite") != std::string::npos);
    CHECK(got[5].message.find("more than once") != std::string::npos);
    check_close(p.seq.forward(sid(1), 4, es[0].x), got[0].y, "good entry");
    // Every failed entry left its session as it was: length 4, same cache.
    for (uint8_t s = 2; s <= 4; ++s) {
        CHECK(err_of(p.bat.forward_raw(sid(s), 5, random_hidden(1, E, 20))) == 3);
        const auto x = random_hidden(2, E, 30u + s);
        check_close(p.seq.forward(sid(s), 4, x), p.bat.forward(sid(s), 4, x),
                    "session " + std::to_string(s) + " unchanged");
    }
    // A batch where every entry fails is still a TENSOR_BATCH.
    const auto all_bad = p.bat.forward_batch({{sid(42), 0, random_hidden(1, E, 1)}});
    CHECK(all_bad.size() == 1 && all_bad[0].code == 2);
}

TEST(forward_batch_frame_errors) {
    Client h;
    h.hello();
    const uint32_t E = h.load(model("tiny-f32.gguf"), 0);
    // Head mode: NOT_SUPPORTED for the whole frame.
    Response r = h.forward_batch_raw({{sid(1), 0, random_hidden(1, E, 1)}});
    CHECK(err_of(r) == 4);
    // Response would exceed max-frame (worst case counts error messages).
    Client c(8192);
    c.hello();
    c.load(model("tiny-f32.gguf"), 1, 0, 4);
    c.open(sid(1), 64);
    std::vector<Client::BatchEntry> es;
    for (uint8_t i = 0; i < 8; ++i) es.push_back({sid(uint8_t(i + 1)), 0, random_hidden(1, E, i)});
    CHECK(err_of(c.forward_batch_raw(es)) == 5);
    // Nothing ran: session 1 is still empty.
    CHECK(err_of(c.forward_raw(sid(1), 1, random_hidden(1, E, 1))) == 3);
    // Malformed payload: n_entries 0.
    Payload p;
    p.u32(0);
    CHECK(err_of(c.call(MsgType::ForwardBatch, p)) == 3);
}

int main(int argc, char** argv) { return cstest::run_all(argc, argv); }
