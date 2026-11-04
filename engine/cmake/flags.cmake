# Compiler flags. Hardening and sanitizers apply to everything (including
# ggml/llama); warnings-as-errors only to engine sources (cs_engine_warnings).

include(CheckCXXCompilerFlag)
include(CheckPIESupported)

if(MSVC)
    if(CS_ENGINE_HARDEN)
        add_compile_options(/GS /guard:cf /sdl-)
        add_link_options(/guard:cf /DYNAMICBASE /NXCOMPAT /HIGHENTROPYVA)
    endif()
else()
    if(CS_ENGINE_HARDEN)
        check_pie_supported()
        set(CMAKE_POSITION_INDEPENDENT_CODE ON)
        add_compile_options(-fstack-protector-strong)
        check_cxx_compiler_flag(-fstack-clash-protection CS_HAVE_STACK_CLASH)
        if(CS_HAVE_STACK_CLASH AND NOT APPLE)
            add_compile_options(-fstack-clash-protection)
        endif()
        if(CMAKE_SYSTEM_PROCESSOR MATCHES "x86_64|AMD64")
            check_cxx_compiler_flag(-fcf-protection=full CS_HAVE_CF_PROT)
            if(CS_HAVE_CF_PROT)
                add_compile_options(-fcf-protection=full)
            endif()
        endif()
        # FORTIFY needs optimisation; skip it for -O0 debug builds.
        add_compile_options(
            "$<$<NOT:$<CONFIG:Debug>>:-U_FORTIFY_SOURCE>"
            "$<$<NOT:$<CONFIG:Debug>>:-D_FORTIFY_SOURCE=3>")
        if(NOT APPLE)
            add_link_options(-Wl,-z,relro -Wl,-z,now -Wl,-z,noexecstack)
        endif()
        add_link_options(-pie)
    endif()

    set(cs_san "")
    if(CS_ENGINE_ASAN)
        list(APPEND cs_san address)
    endif()
    if(CS_ENGINE_UBSAN)
        list(APPEND cs_san undefined)
    endif()
    if(cs_san)
        list(JOIN cs_san "," cs_san_list)
        add_compile_options(-fsanitize=${cs_san_list} -fno-omit-frame-pointer -fno-sanitize-recover=all)
        add_link_options(-fsanitize=${cs_san_list})
        # ASan replaces the allocator; FORTIFY's checks conflict with it.
        add_compile_options(-U_FORTIFY_SOURCE)
        if(CS_ENGINE_UBSAN)
            # The vptr check probes memory through a pipe it creates on demand;
            # after sandbox lockdown pipe2() is refused and every virtual call
            # is reported as an invalid vptr.
            add_compile_options(-fno-sanitize=vptr)
            # ggml calls its from_float converters through a pointer typed
            # with void* (upstream; harmless on every ABI we target). clang's
            # -fsanitize=function would stop every test on it.
            if(CMAKE_C_COMPILER_ID MATCHES "Clang")
                add_compile_options(-fno-sanitize=function)
            endif()
        endif()
    endif()
endif()

function(cs_engine_warnings target)
    if(MSVC)
        target_compile_options(${target} PRIVATE /W4 $<$<BOOL:${CS_ENGINE_WERROR}>:/WX>)
        # getenv/strerror/fopen are fine here; silence MSVC's C4996 "unsafe".
        target_compile_definitions(${target} PRIVATE _CRT_SECURE_NO_WARNINGS NOMINMAX)
    else()
        target_compile_options(${target} PRIVATE
            -Wall -Wextra -Wshadow -Wconversion -Wno-sign-conversion
            -Wnon-virtual-dtor -Wformat=2 -Wimplicit-fallthrough
            $<$<BOOL:${CS_ENGINE_WERROR}>:-Werror>)
    endif()
endfunction()
