cmake_minimum_required(VERSION 3.21)
project(cs_engine VERSION 0.1.0 LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_EXPORT_COMPILE_COMMANDS ON)

if(NOT CMAKE_BUILD_TYPE AND NOT CMAKE_CONFIGURATION_TYPES)
    set(CMAKE_BUILD_TYPE Release CACHE STRING "Build type" FORCE)
endif()

option(CS_ENGINE_TESTS    "Build engine tests"                                   ON)
option(CS_ENGINE_WERROR   "Treat warnings in engine sources as errors"           ON)
option(CS_ENGINE_HARDEN   "Hardening flags (stack protector, FORTIFY, PIE, RELRO)" ON)
option(CS_ENGINE_ASAN     "Build everything with AddressSanitizer"              OFF)
option(CS_ENGINE_UBSAN    "Build everything with UndefinedBehaviorSanitizer"    OFF)
option(CS_ENGINE_FUZZ     "Only build the protocol parser + libFuzzer target (clang)" OFF)

include(cmake/flags.cmake)

# --- protocol parser: pure, no I/O, no third-party deps -------------------
add_library(cs_protocol STATIC src/protocol.cpp)
target_include_directories(cs_protocol PUBLIC src)
cs_engine_warnings(cs_protocol)

if(CS_ENGINE_FUZZ)
    if(NOT CMAKE_CXX_COMPILER_ID MATCHES "Clang")
        message(FATAL_ERROR "CS_ENGINE_FUZZ needs clang (-DCMAKE_CXX_COMPILER=clang++)")
    endif()
    add_executable(fuzz_frame fuzz/fuzz_frame.cpp)
    target_compile_options(cs_protocol PRIVATE -fsanitize=fuzzer-no-link,address,undefined)
    target_compile_options(fuzz_frame PRIVATE -fsanitize=fuzzer,address,undefined)
    target_link_options(fuzz_frame PRIVATE -fsanitize=fuzzer,address,undefined)
    target_link_libraries(fuzz_frame PRIVATE cs_protocol)
    cs_engine_warnings(fuzz_frame)
    return()
endif()

# --- llama.cpp / ggml (pinned, static) ------------------------------------
include(cmake/deps.cmake)
cs_verify_llama_checkout()

set(BUILD_SHARED_LIBS     OFF CACHE BOOL "" FORCE)
set(LLAMA_BUILD_COMMON    OFF CACHE BOOL "" FORCE)
set(LLAMA_BUILD_TESTS     OFF CACHE BOOL "" FORCE)
set(LLAMA_BUILD_TOOLS     OFF CACHE BOOL "" FORCE)
set(LLAMA_BUILD_EXAMPLES  OFF CACHE BOOL "" FORCE)
set(LLAMA_BUILD_SERVER    OFF CACHE BOOL "" FORCE)
set(LLAMA_BUILD_APP       OFF CACHE BOOL "" FORCE)
set(LLAMA_OPENSSL         OFF CACHE BOOL "" FORCE)
set(LLAMA_BUILD_NUMBER    "${CS_LLAMA_CPP_TAG}" CACHE STRING "" FORCE)
set(LLAMA_BUILD_COMMIT    "${CS_LLAMA_CPP_SHA}" CACHE STRING "" FORCE)
set(GGML_BACKEND_DL       OFF CACHE BOOL "" FORCE)
# ggml's own pthread pool, no libgomp. The pool starts lazily on the first
# compute (after lockdown); seccomp allows clone only with CLONE_THREAD.
set(GGML_OPENMP           OFF CACHE BOOL "" FORCE)
# GGML_NATIVE / GGML_CUDA / GGML_METAL / GGML_VULKAN / ... pass straight through.

# llama.cpp and ggml are C++17 code. Built as C++20, MSVC makes u8"" literals
# char8_t and llama-chat.cpp stops compiling (C2280/C2664), so the
# third-party targets get C++17 and only our own targets below get C++20.
set(CMAKE_CXX_STANDARD 17)
add_subdirectory("${CS_LLAMA_CPP_DIR}" third_party/llama.cpp EXCLUDE_FROM_ALL SYSTEM)
set(CMAKE_CXX_STANDARD 20)

# --- engine core (everything except main) ---------------------------------
add_library(cs_engine_core STATIC
    src/engine.cpp
    src/model.cpp
    src/compute.cpp
    src/blocks.cpp
    src/head.cpp
    src/sandbox.cpp
    src/log.cpp
    src/pipe_io.cpp)
target_include_directories(cs_engine_core PUBLIC src)
target_link_libraries(cs_engine_core PUBLIC cs_protocol llama ggml)
configure_file(cmake/build_info.hpp.in "${CMAKE_CURRENT_BINARY_DIR}/generated/cs_build_info.hpp" @ONLY)
target_include_directories(cs_engine_core PRIVATE "${CMAKE_CURRENT_BINARY_DIR}/generated")
cs_engine_warnings(cs_engine_core)
if(WIN32)
    # advapi32: token privileges and integrity level (sandbox.cpp).
    target_link_libraries(cs_engine_core PUBLIC kernel32 advapi32)
endif()

add_executable(cs-engine src/main.cpp)
target_link_libraries(cs-engine PRIVATE cs_engine_core)
cs_engine_warnings(cs-engine)

install(TARGETS cs-engine RUNTIME DESTINATION bin)

if(CS_ENGINE_TESTS)
    enable_testing()
    add_subdirectory(tests)
endif()
