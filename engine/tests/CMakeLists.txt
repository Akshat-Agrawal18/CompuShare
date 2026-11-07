find_package(Python3 3.9 REQUIRED COMPONENTS Interpreter)

add_executable(cs-test-quantize quantize_tool.cpp)
target_link_libraries(cs-test-quantize PRIVATE ggml)

set(CS_TEST_MODELS "${CMAKE_BINARY_DIR}/models")
set(CS_TEST_ENV
    "CS_TEST_MODELS=${CS_TEST_MODELS}"
    "CS_ENGINE_BIN=$<TARGET_FILE:cs-engine>"
    "PYTHONDONTWRITEBYTECODE=1")

add_test(NAME make_models
    COMMAND Python3::Interpreter "${CMAKE_CURRENT_SOURCE_DIR}/py/make_models.py"
            --out "${CS_TEST_MODELS}" --quantize "$<TARGET_FILE:cs-test-quantize>")
set_tests_properties(make_models PROPERTIES FIXTURES_SETUP models TIMEOUT 600)

function(cs_engine_test name)
    add_executable(${name} ${name}.cpp)
    target_link_libraries(${name} PRIVATE cs_engine_core)
    target_include_directories(${name} PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}")
    cs_engine_warnings(${name})
    add_test(NAME ${name} COMMAND ${name})
    set_tests_properties(${name} PROPERTIES
        FIXTURES_REQUIRED models ENVIRONMENT "${CS_TEST_ENV}" TIMEOUT 900)
endfunction()

cs_engine_test(test_protocol)
cs_engine_test(test_engine)
cs_engine_test(test_oracle)
# One lockdown test per OS. Each locks down for good: the Linux one in a
# forked child, the macOS and Windows ones as their whole test process.
if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    cs_engine_test(test_sandbox)
elseif(APPLE)
    cs_engine_test(test_sandbox_macos)
elseif(WIN32)
    cs_engine_test(test_sandbox_windows)
endif()

add_test(NAME pytest_e2e
    COMMAND Python3::Interpreter -m pytest -q -p no:cacheprovider "${CMAKE_CURRENT_SOURCE_DIR}/py")
set_tests_properties(pytest_e2e PROPERTIES
    FIXTURES_REQUIRED models ENVIRONMENT "${CS_TEST_ENV}" TIMEOUT 1800)
