cmake_minimum_required(VERSION 3.22)

project(tapback-qt VERSION 0.1.0 LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_EXPORT_COMPILE_COMMANDS ON)

option(TAPBACK_COVERAGE "Build for gcov, as the gui CI job does" OFF)

get_filename_component(REPO_ROOT "${CMAKE_CURRENT_SOURCE_DIR}/../.." ABSOLUTE)
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${REPO_ROOT}/rust-toolchain.toml")

file(SHA256 "${REPO_ROOT}/rust-toolchain.toml" _TAPBACK_CURRENT_TOOLCHAIN_HASH)
set(_TAPBACK_REFRESH_TOOLCHAIN FALSE)
if(NOT DEFINED Rust_TOOLCHAIN)
    set(_TAPBACK_REFRESH_TOOLCHAIN TRUE)
elseif(DEFINED _TAPBACK_RUST_TOOLCHAIN_HASH
       AND DEFINED _TAPBACK_RUST_TOOLCHAIN_AUTO
       AND Rust_TOOLCHAIN STREQUAL _TAPBACK_RUST_TOOLCHAIN_AUTO
       AND NOT _TAPBACK_CURRENT_TOOLCHAIN_HASH STREQUAL _TAPBACK_RUST_TOOLCHAIN_HASH)
    set(_TAPBACK_REFRESH_TOOLCHAIN TRUE)
endif()

if(_TAPBACK_REFRESH_TOOLCHAIN)
    find_program(_RUSTUP_EXE rustup HINTS "$ENV{HOME}/.cargo/bin" "$ENV{CARGO_HOME}/bin")
    if(_RUSTUP_EXE)
        execute_process(
            COMMAND "${_RUSTUP_EXE}" show active-toolchain
            WORKING_DIRECTORY "${REPO_ROOT}"
            OUTPUT_VARIABLE _ACTIVE_TOOLCHAIN
            OUTPUT_STRIP_TRAILING_WHITESPACE
            ERROR_QUIET
            RESULT_VARIABLE _RUSTUP_RC
        )
        if(_RUSTUP_RC EQUAL 0 AND _ACTIVE_TOOLCHAIN MATCHES "^([^ \t\r\n]+)")
            set(Rust_TOOLCHAIN "${CMAKE_MATCH_1}" CACHE STRING "Rustup toolchain from rust-toolchain.toml" FORCE)
            set(_TAPBACK_RUST_TOOLCHAIN_AUTO "${CMAKE_MATCH_1}" CACHE INTERNAL "Auto-detected rustup toolchain")
            set(_TAPBACK_RUST_TOOLCHAIN_HASH "${_TAPBACK_CURRENT_TOOLCHAIN_HASH}" CACHE INTERNAL "rust-toolchain.toml hash")
            unset(Rust_COMPILER_CACHED CACHE)
            unset(Rust_CARGO_CACHED CACHE)
            unset(CORROSION_TOOLS_RUST_TOOLCHAIN CACHE)
        endif()
    endif()
endif()

find_package(Corrosion REQUIRED)
find_package(Threads REQUIRED)
find_package(Qt6 6.12 REQUIRED COMPONENTS Quick QuickControls2 Test)

qt_standard_project_setup(REQUIRES 6.12)

find_program(UNIFFI_BINDGEN_CPP uniffi-bindgen-cpp
    NO_CACHE
    HINTS
        "$ENV{CARGO_INSTALL_ROOT}/bin"
        "$ENV{CARGO_HOME}/bin"
        "$ENV{HOME}/.cargo/bin"
)
if(NOT UNIFFI_BINDGEN_CPP)
    message(FATAL_ERROR "uniffi-bindgen-cpp (v0.10.0+v0.31.0) was not found")
endif()

corrosion_import_crate(
    MANIFEST_PATH "${REPO_ROOT}/Cargo.toml"
    CRATES tapback-ffi
    LOCKED
)

set(TAPBACK_BINDINGS_DIR "${CMAKE_BINARY_DIR}/bindings")
set(TAPBACK_GENERATED_CPP "${TAPBACK_BINDINGS_DIR}/tapback_ffi.cpp")
set(TAPBACK_GENERATED_HPP "${TAPBACK_BINDINGS_DIR}/tapback_ffi.hpp")
set(TAPBACK_GENERATED_SCAFFOLDING_HPP "${TAPBACK_BINDINGS_DIR}/tapback_ffi_scaffolding.hpp")

add_custom_command(
    OUTPUT
        "${TAPBACK_GENERATED_CPP}"
        "${TAPBACK_GENERATED_HPP}"
        "${TAPBACK_GENERATED_SCAFFOLDING_HPP}"
    COMMAND "${CMAKE_COMMAND}" -E make_directory "${TAPBACK_BINDINGS_DIR}"
    COMMAND "${UNIFFI_BINDGEN_CPP}"
        --library "$<TARGET_FILE:tapback_ffi-shared>"
        --out-dir "${TAPBACK_BINDINGS_DIR}"
    DEPENDS
        tapback_ffi-shared
        "$<TARGET_FILE:tapback_ffi-shared>"
        "${UNIFFI_BINDGEN_CPP}"
    WORKING_DIRECTORY "${REPO_ROOT}"
    COMMENT "Generating UniFFI C++ bindings for tapback-ffi"
    VERBATIM
)

# Generated UniFFI code is compiled without -Werror so upstream generator warnings never fail CI.
add_library(tapback_bindings STATIC "${TAPBACK_GENERATED_CPP}")
target_compile_features(tapback_bindings PUBLIC cxx_std_20)
target_include_directories(tapback_bindings PUBLIC "${TAPBACK_BINDINGS_DIR}")
target_link_libraries(tapback_bindings PUBLIC tapback_ffi-static Threads::Threads)

if(APPLE)
    set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${REPO_ROOT}/Cargo.lock")
    file(SHA256 "${REPO_ROOT}/Cargo.lock" _TAPBACK_CURRENT_CARGO_LOCK_HASH)
    if(NOT DEFINED _TAPBACK_APPLE_NATIVE_LIBS
       OR NOT "${_TAPBACK_CURRENT_CARGO_LOCK_HASH}" STREQUAL "${_TAPBACK_CARGO_LOCK_HASH}")
        get_target_property(_CARGO_EXE Rust::Cargo IMPORTED_LOCATION)
        get_target_property(_RUSTC_EXE Rust::Rustc IMPORTED_LOCATION)
        execute_process(
            COMMAND "${CMAKE_COMMAND}" -E env "RUSTC=${_RUSTC_EXE}" "CARGO_TERM_COLOR=never"
                "${_CARGO_EXE}" rustc --color=never --locked -p tapback-ffi --lib --crate-type staticlib
                --target-dir "${CMAKE_BINARY_DIR}/cargo-native-libs"
                -- --print native-static-libs
            WORKING_DIRECTORY "${REPO_ROOT}"
            OUTPUT_QUIET
            ERROR_VARIABLE _APPLE_NATIVE_LIBS_OUT
            RESULT_VARIABLE _APPLE_NATIVE_LIBS_RC
        )
        if(NOT _APPLE_NATIVE_LIBS_RC EQUAL 0)
            message(FATAL_ERROR "Failed to inspect native-static-libs for tapback-ffi: ${_APPLE_NATIVE_LIBS_OUT}")
        endif()
        set(_parsed_apple_libs "")
        if(_APPLE_NATIVE_LIBS_OUT MATCHES "native-static-libs: ([^\r\n]+)")
            string(ASCII 27 _esc)
            string(REGEX REPLACE "${_esc}\\[[0-9;]*[A-Za-z]" "" _native_line "${CMAKE_MATCH_1}")
            string(STRIP "${_native_line}" _native_line)
            string(REPLACE " " ";" _native_tokens "${_native_line}")
            set(_expect_framework FALSE)
            foreach(_tok IN LISTS _native_tokens)
                if(_expect_framework)
                    if(_tok MATCHES "^[A-Za-z0-9_.+-]+$")
                        list(APPEND _parsed_apple_libs "-framework ${_tok}")
                    endif()
                    set(_expect_framework FALSE)
                elseif(_tok STREQUAL "-framework")
                    set(_expect_framework TRUE)
                elseif(_tok MATCHES "^-l[A-Za-z0-9_.+-]+$" AND NOT _tok STREQUAL "-lc" AND NOT _tok STREQUAL "-lm" AND NOT _tok STREQUAL "-lSystem")
                    list(APPEND _parsed_apple_libs "${_tok}")
                endif()
            endforeach()
            list(REMOVE_DUPLICATES _parsed_apple_libs)
        endif()
        set(_TAPBACK_APPLE_NATIVE_LIBS "${_parsed_apple_libs}" CACHE INTERNAL "macOS native libs for tapback-ffi")
        set(_TAPBACK_CARGO_LOCK_HASH "${_TAPBACK_CURRENT_CARGO_LOCK_HASH}" CACHE INTERNAL "Cargo.lock hash for macOS native libs")
    endif()
    if(_TAPBACK_APPLE_NATIVE_LIBS)
        target_link_libraries(tapback_bindings PUBLIC ${_TAPBACK_APPLE_NATIVE_LIBS})
    endif()
endif()

function(tapback_warnings target)
    target_compile_options(${target} PRIVATE -Wall -Wextra -Werror)
    if(TAPBACK_COVERAGE)
        target_compile_options(${target} PRIVATE --coverage)
        target_link_options(${target} PRIVATE --coverage)
    endif()
endfunction()

qt_add_qml_module(tapback_window
    STATIC
    URI Tapback
    VERSION 1.0
    OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/qml/Tapback"
    SOURCES
        src/overloaded.h
        src/formatters.h
        src/formatters.cpp
        src/window_settings.h
        src/window_settings.cpp
        src/chats_model.h
        src/chats_model.cpp
        src/messages_model.h
        src/messages_model.cpp
        src/search_model.h
        src/search_model.cpp
        src/new_chat_model.h
        src/new_chat_model.cpp
        src/session_port.h
        src/ffi_session_port.h
        src/ffi_session_port.cpp
        src/session_bridge.h
        src/session_bridge.cpp
    QML_FILES
        qml/Main.qml
        qml/ChatListPane.qml
        qml/ConversationPane.qml
        qml/MessageBubble.qml
        qml/ThreadOverlay.qml
        qml/ComposeBar.qml
        qml/AvatarBadge.qml
        qml/NewChatDialog.qml
        qml/ShortcutsDialog.qml
        qml/SmoothWheelHandler.qml
)
target_include_directories(tapback_window PUBLIC "${CMAKE_CURRENT_SOURCE_DIR}/src")
target_link_libraries(tapback_window PUBLIC tapback_bindings Qt6::Quick Qt6::QuickControls2)
tapback_warnings(tapback_window)

qt_add_executable(tapback-qt src/main.cpp)
target_link_libraries(tapback-qt PRIVATE tapback_window tapback_windowplugin)
target_compile_definitions(tapback-qt PRIVATE TAPBACK_QT_VERSION="${PROJECT_VERSION}")
tapback_warnings(tapback-qt)
install(TARGETS tapback-qt)

enable_testing()

add_executable(bindings_smoke tests/bindings_smoke.cpp)
tapback_warnings(bindings_smoke)
target_include_directories(bindings_smoke PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/src")
target_link_libraries(bindings_smoke PRIVATE tapback_bindings)

add_test(
    NAME bindings_smoke
    COMMAND "${CMAKE_COMMAND}"
        "-DBINARY=$<TARGET_FILE:bindings_smoke>"
        "-DFAKE_IMSG=$<TARGET_FILE:tapback-fake-imsg>"
        "-DSCRIPT=${CMAKE_CURRENT_SOURCE_DIR}/tests/fixtures/basic_session.json"
        -P "${CMAKE_CURRENT_SOURCE_DIR}/tests/run_with_fake_imsg.cmake"
)
set_tests_properties(bindings_smoke PROPERTIES TIMEOUT 60)

set(TAPBACK_TEST_SCREENS "${CMAKE_BINARY_DIR}/test-screens.json")
file(WRITE "${TAPBACK_TEST_SCREENS}"
    "{\"screens\": [{\"name\": \"large\", \"x\": 0, \"y\": 0, \"width\": 1920, \"height\": 1080, "
    "\"logicalDpi\": 96, \"logicalBaseDpi\": 96, \"dpr\": 1}, {\"name\": \"small\", \"x\": 1920, "
    "\"y\": 0, \"width\": 1024, \"height\": 600, \"logicalDpi\": 96, \"logicalBaseDpi\": 96, "
    "\"dpr\": 1}]}\n")

qt_add_executable(formatters_test tests/formatters_test.cpp)
target_link_libraries(formatters_test PRIVATE tapback_window Qt6::Test)
tapback_warnings(formatters_test)
add_test(NAME formatters_test COMMAND formatters_test)
set_tests_properties(formatters_test PROPERTIES
    ENVIRONMENT "QT_QPA_PLATFORM=offscreen;DISPLAY=;WAYLAND_DISPLAY="
    TIMEOUT 60
)

add_test(
    NAME formatters_test_refuses_desktop
    COMMAND "${CMAKE_COMMAND}"
        "-DBINARY=$<TARGET_FILE:formatters_test>"
        -P "${CMAKE_CURRENT_SOURCE_DIR}/tests/refuses.cmake"
)
set_tests_properties(formatters_test_refuses_desktop PROPERTIES
    ENVIRONMENT "QT_QPA_PLATFORM=offscreen;DISPLAY=;WAYLAND_DISPLAY="
    TIMEOUT 60
)

qt_add_executable(window_settings_test tests/window_settings_test.cpp)
target_link_libraries(window_settings_test PRIVATE tapback_window Qt6::Test)
tapback_warnings(window_settings_test)
add_test(NAME window_settings_test COMMAND window_settings_test)
set_tests_properties(window_settings_test PROPERTIES
    ENVIRONMENT "QT_QPA_PLATFORM=offscreen:configfile=${TAPBACK_TEST_SCREENS};DISPLAY=;WAYLAND_DISPLAY="
    TIMEOUT 60
)

qt_add_executable(chats_model_test tests/chats_model_test.cpp)
target_link_libraries(chats_model_test PRIVATE tapback_window Qt6::Test)
tapback_warnings(chats_model_test)
add_test(NAME chats_model_test COMMAND chats_model_test)
set_tests_properties(chats_model_test PROPERTIES
    ENVIRONMENT "QT_QPA_PLATFORM=offscreen;DISPLAY=;WAYLAND_DISPLAY="
    TIMEOUT 60
)

qt_add_executable(messages_model_test tests/messages_model_test.cpp)
target_link_libraries(messages_model_test PRIVATE tapback_window Qt6::Test)
tapback_warnings(messages_model_test)
add_test(NAME messages_model_test COMMAND messages_model_test)
set_tests_properties(messages_model_test PROPERTIES
    ENVIRONMENT "QT_QPA_PLATFORM=offscreen;DISPLAY=;WAYLAND_DISPLAY="
    TIMEOUT 60
)

qt_add_executable(search_model_test tests/search_model_test.cpp)
target_link_libraries(search_model_test PRIVATE tapback_window Qt6::Test)
tapback_warnings(search_model_test)
add_test(NAME search_model_test COMMAND search_model_test)
set_tests_properties(search_model_test PROPERTIES
    ENVIRONMENT "QT_QPA_PLATFORM=offscreen;DISPLAY=;WAYLAND_DISPLAY="
    TIMEOUT 60
)

qt_add_executable(new_chat_model_test tests/new_chat_model_test.cpp)
target_link_libraries(new_chat_model_test PRIVATE tapback_window Qt6::Test)
tapback_warnings(new_chat_model_test)
add_test(NAME new_chat_model_test COMMAND new_chat_model_test)
set_tests_properties(new_chat_model_test PROPERTIES
    ENVIRONMENT "QT_QPA_PLATFORM=offscreen;DISPLAY=;WAYLAND_DISPLAY="
    TIMEOUT 60
)

qt_add_executable(session_bridge_test tests/session_bridge_test.cpp)
target_link_libraries(session_bridge_test PRIVATE tapback_window Qt6::Test)
tapback_warnings(session_bridge_test)
add_test(NAME session_bridge_test COMMAND session_bridge_test)
set_tests_properties(session_bridge_test PROPERTIES
    ENVIRONMENT "QT_QPA_PLATFORM=offscreen;DISPLAY=;WAYLAND_DISPLAY="
    TIMEOUT 60
)

qt_add_executable(window_test tests/window_test.cpp)
target_link_libraries(window_test PRIVATE tapback_window tapback_windowplugin Qt6::Test)
tapback_warnings(window_test)
add_test(
    NAME window_test
    COMMAND "${CMAKE_COMMAND}"
        "-DBINARY=$<TARGET_FILE:window_test>"
        "-DFAKE_IMSG=$<TARGET_FILE:tapback-fake-imsg>"
        "-DSCRIPT=${CMAKE_CURRENT_SOURCE_DIR}/tests/fixtures/window_session.json"
        -P "${CMAKE_CURRENT_SOURCE_DIR}/tests/run_with_fake_imsg.cmake"
)
set_tests_properties(window_test PROPERTIES TIMEOUT 60)
