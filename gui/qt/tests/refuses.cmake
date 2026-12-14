# Verifies that an offscreen-guarded Qt test binary refuses to launch when
# QT_QPA_PLATFORM is unset/non-offscreen or when DISPLAY / WAYLAND_DISPLAY is set.
# Usage: cmake -DBINARY=<path-to-test-exe> -P refuses.cmake

if(NOT DEFINED BINARY OR "${BINARY}" STREQUAL "")
    message(FATAL_ERROR "BINARY must be set to the test executable path")
endif()
if(NOT EXISTS "${BINARY}")
    message(FATAL_ERROR "Test executable does not exist: ${BINARY}")
endif()

function(expect_refused label)
    cmake_parse_arguments(ARG "" "" "ENV" ${ARGN})
    execute_process(
        COMMAND "${CMAKE_COMMAND}" -E env
            --unset=QT_QPA_PLATFORM
            --unset=DISPLAY
            --unset=WAYLAND_DISPLAY
            ${ARG_ENV}
            "${BINARY}"
        RESULT_VARIABLE rc
        OUTPUT_VARIABLE stdout_out
        ERROR_VARIABLE stderr_out
    )
    if(NOT rc MATCHES "^[0-9]+$")
        message(FATAL_ERROR
            "Failed to run ${BINARY} (${label}): ${rc}\n"
            "stdout: ${stdout_out}\nstderr: ${stderr_out}")
    endif()
    if(rc EQUAL 0)
        message(FATAL_ERROR
            "Expected ${BINARY} to refuse (${label}), but it exited 0.\n"
            "stdout: ${stdout_out}\nstderr: ${stderr_out}")
    endif()
    if(NOT stderr_out MATCHES "Refusing")
        message(FATAL_ERROR
            "Expected ${BINARY} to explain refusal on stderr (${label}), got rc=${rc}:\n"
            "stdout: ${stdout_out}\nstderr: ${stderr_out}")
    endif()
endfunction()

expect_refused("QT_QPA_PLATFORM unset")
expect_refused("QT_QPA_PLATFORM=xcb" ENV "QT_QPA_PLATFORM=xcb")
expect_refused("DISPLAY=:0" ENV "QT_QPA_PLATFORM=offscreen" "DISPLAY=:0")
expect_refused("WAYLAND_DISPLAY=wayland-0" ENV "QT_QPA_PLATFORM=offscreen" "WAYLAND_DISPLAY=wayland-0")
