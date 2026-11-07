// Request dispatcher: one decoded frame in, one encoded response frame out.
// Independent of pipes so it can be driven in-process by tests.
#pragma once

#include <cstdint>
#include <memory>
#include <span>
#include <string>
#include <vector>

#include "protocol.hpp"

namespace cs {

class Compute;
class Vocab;
class HeadModel;
class BlocksModel;
struct HParams;

class Engine {
public:
    // cpu_only: never use a GPU device, even when one is compiled in and
    // present (`cs-engine --cpu-only`).
    explicit Engine(uint32_t max_frame = proto::kDefaultMaxFrame, bool cpu_only = false);
    ~Engine();
    Engine(const Engine&) = delete;
    Engine& operator=(const Engine&) = delete;

    struct Outcome {
        std::vector<uint8_t> response;
        bool shutdown = false;   // SHUTDOWN handled: write response, exit 0
        bool loaded = false;     // this request was a successful LOAD
        bool is_error = false;
    };

    // `h` must already have passed proto::parse_header.
    Outcome handle(const proto::Header& h, std::span<const uint8_t> payload);

    bool is_loaded() const { return loaded_; }
    bool uses_gpu() const;

private:
    enum class Mode { None, Head, Blocks };
    std::vector<uint8_t> dispatch(uint64_t id, const proto::Request& req, Outcome& out);

    uint32_t max_frame_;
    bool cpu_only_;
    bool hello_ = false;
    bool loaded_ = false;
    Mode mode_ = Mode::None;
    uint64_t served_ = 0;
    std::unique_ptr<HParams> hp_;
    std::unique_ptr<Compute> compute_;
    std::unique_ptr<Vocab> vocab_;
    std::unique_ptr<HeadModel> head_;
    std::unique_ptr<BlocksModel> blocks_;
};

}  // namespace cs
