# Pinned third-party dependencies. Single source of truth: scripts/fetch-deps.sh
# parses these two lines, so keep the `set(NAME "value")` form.
set(CS_LLAMA_CPP_TAG "b12087")
set(CS_LLAMA_CPP_SHA "28b812d6cb9cfe569d368c2774c3886ad4fe10e8")
set(CS_LLAMA_CPP_URL "https://github.com/ggml-org/llama.cpp.git")

set(CS_LLAMA_CPP_DIR "${CMAKE_CURRENT_LIST_DIR}/../third_party/llama.cpp")
get_filename_component(CS_LLAMA_CPP_DIR "${CS_LLAMA_CPP_DIR}" ABSOLUTE)

function(cs_verify_llama_checkout)
    if(NOT EXISTS "${CS_LLAMA_CPP_DIR}/CMakeLists.txt")
        message(FATAL_ERROR
            "llama.cpp checkout missing at ${CS_LLAMA_CPP_DIR}.\n"
            "Run: engine/scripts/fetch-deps.sh")
    endif()
    find_package(Git QUIET)
    if(NOT GIT_FOUND)
        message(FATAL_ERROR "git is required to verify the llama.cpp checkout")
    endif()
    execute_process(
        COMMAND "${GIT_EXECUTABLE}" -C "${CS_LLAMA_CPP_DIR}" rev-parse HEAD
        OUTPUT_VARIABLE head OUTPUT_STRIP_TRAILING_WHITESPACE
        RESULT_VARIABLE rc ERROR_QUIET)
    if(NOT rc EQUAL 0)
        message(FATAL_ERROR
            "${CS_LLAMA_CPP_DIR} is not a git checkout. Run: engine/scripts/fetch-deps.sh")
    endif()
    if(NOT head STREQUAL CS_LLAMA_CPP_SHA)
        message(FATAL_ERROR
            "llama.cpp checkout is at ${head}, expected ${CS_LLAMA_CPP_SHA} "
            "(${CS_LLAMA_CPP_TAG}). Run: engine/scripts/fetch-deps.sh")
    endif()
    execute_process(
        COMMAND "${GIT_EXECUTABLE}" -C "${CS_LLAMA_CPP_DIR}" status --porcelain --untracked-files=no
        OUTPUT_VARIABLE dirty OUTPUT_STRIP_TRAILING_WHITESPACE ERROR_QUIET)
    if(NOT dirty STREQUAL "")
        message(FATAL_ERROR
            "llama.cpp checkout has local modifications:\n${dirty}\n"
            "Run: engine/scripts/fetch-deps.sh --force")
    endif()
    message(STATUS "llama.cpp ${CS_LLAMA_CPP_TAG} @ ${CS_LLAMA_CPP_SHA} verified")
endfunction()
