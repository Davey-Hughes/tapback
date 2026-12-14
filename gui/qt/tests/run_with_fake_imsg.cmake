# Runs a test binary in an isolated temporary environment with synthetic `imsg` and `sips`
# shims on PATH, isolated HOME / XDG_* directories, and offscreen Qt defaults.
#
# Required:
#   -DBINARY=<path>      Test executable to run
#   -DFAKE_IMSG=<path>   Path to built tapback-fake-imsg binary
# Optional:
#   -DSCRIPT=<path>      JSON script file for TAPBACK_FAKE_IMSG_SCRIPT
#   -DCONFIG_TOML=<str>  Overrides generated config.toml contents
#   -DTEST_ARGS=<list>   Semicolon-separated extra args passed to BINARY

if(NOT DEFINED BINARY OR "${BINARY}" STREQUAL "")
    message(FATAL_ERROR "BINARY must be set")
endif()
if(NOT EXISTS "${BINARY}")
    message(FATAL_ERROR "Test binary does not exist: ${BINARY}")
endif()
if(NOT DEFINED FAKE_IMSG OR "${FAKE_IMSG}" STREQUAL "")
    message(FATAL_ERROR "FAKE_IMSG must be set")
endif()
if(NOT EXISTS "${FAKE_IMSG}")
    message(FATAL_ERROR "tapback-fake-imsg binary does not exist: ${FAKE_IMSG}")
endif()

if(DEFINED ENV{TMPDIR} AND NOT "$ENV{TMPDIR}" STREQUAL "")
    set(_tmp_root "$ENV{TMPDIR}")
else()
    set(_tmp_root "/tmp")
endif()

string(TIMESTAMP _stamp "%Y%m%d%H%M%S")
string(RANDOM LENGTH 8 ALPHABET "0123456789abcdef" _rand)
set(_workdir "${_tmp_root}/tapback-qt-test-${_stamp}-${_rand}")

set(_bin_dir "${_workdir}/bin")
set(_home_dir "${_workdir}/home")
set(_config_dir "${_workdir}/config")
set(_state_dir "${_workdir}/state")
set(_cache_dir "${_workdir}/cache")

file(MAKE_DIRECTORY
    "${_bin_dir}"
    "${_home_dir}"
    "${_config_dir}/tapback"
    "${_state_dir}"
    "${_cache_dir}"
)

# Pin `[photos].inline = false` by default so GUI tests verify inline previews stay enabled.
set(_default_config_toml
    "[ui]\nopen_command = \"true\"\n\n[photos]\ninline = false\nprefetch_max_mb = 10\n"
)
if(DEFINED CONFIG_TOML)
    set(_config_toml "${CONFIG_TOML}")
else()
    set(_config_toml "${_default_config_toml}")
endif()
file(WRITE "${_config_dir}/tapback/config.toml" "${_config_toml}")

string(REPLACE "'" "'\\''" _escaped_fake_imsg "${FAKE_IMSG}")
file(WRITE "${_bin_dir}/imsg" "#!/bin/sh\nexec '${_escaped_fake_imsg}' \"$@\"\n")

# Emit a valid 1x1 baseline grayscale JPEG (331 bytes) via POSIX octal printf escapes so no
# external image tool or platform-specific base64 flag is required on Linux or macOS.
file(WRITE "${_bin_dir}/sips" [=[#!/bin/sh
set -eu
out=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --out)
            shift
            out="${1:-}"
            ;;
    esac
    [ "$#" -gt 0 ] && shift
done
if [ -z "$out" ]; then
    echo "sips: missing --out path" >&2
    exit 1
fi
printf '\377\330\377\340\000\020\112\106\111\106\000\001\001\000\000\001\000\001\000\000\377\333\000\103\000\006\004\005\006\005\004\006\006\005\006\007\007\006\010\012\020\012\012\011\011\012\024\016\017\014\020\027\024\030\030\027\024\026\026\032\035\045\037\032\033\043\034\026\026\040\054\040\043\046\047\051\052\051\031\037\055\060\055\050\060\045\050\051\050\377\300\000\013\010\000\001\000\001\001\001\021\000\377\304\000\037\000\000\001\005\001\001\001\001\001\001\000\000\000\000\000\000\000\000\001\002\003\004\005\006\007\010\011\012\013\377\304\000\265\020\000\002\001\003\003\002\004\003\005\005\004\004\000\000\001\175\001\002\003\000\004\021\005\022\041\061\101\006\023\121\141\007\042\161\024\062\201\221\241\010\043\102\261\301\025\122\321\360\044\063\142\162\202\011\012\026\027\030\031\032\045\046\047\050\051\052\064\065\066\067\070\071\072\103\104\105\106\107\110\111\112\123\124\125\126\127\130\131\132\143\144\145\146\147\150\151\152\163\164\165\166\167\170\171\172\203\204\205\206\207\210\211\212\222\223\224\225\226\227\230\231\232\242\243\244\245\246\247\250\251\252\262\263\264\265\266\267\270\271\272\302\303\304\305\306\307\310\311\312\322\323\324\325\326\327\330\331\332\341\342\343\344\345\346\347\350\351\352\361\362\363\364\365\366\367\370\371\372\377\332\000\010\001\001\000\000\077\000\053\377\331' > "$out"
]=])

file(CHMOD "${_bin_dir}/imsg" "${_bin_dir}/sips"
    FILE_PERMISSIONS
        OWNER_READ OWNER_WRITE OWNER_EXECUTE
        GROUP_READ GROUP_EXECUTE
        WORLD_READ WORLD_EXECUTE
)

set(_env_args
    --unset=DISPLAY
    --unset=WAYLAND_DISPLAY
    "QT_QPA_PLATFORM=offscreen"
    "PATH=${_bin_dir}:$ENV{PATH}"
    "HOME=${_home_dir}"
    "XDG_CONFIG_HOME=${_config_dir}"
    "XDG_STATE_HOME=${_state_dir}"
    "XDG_CACHE_HOME=${_cache_dir}"
)
if(DEFINED SCRIPT AND NOT "${SCRIPT}" STREQUAL "")
    list(APPEND _env_args "TAPBACK_FAKE_IMSG_SCRIPT=${SCRIPT}")
else()
    list(APPEND _env_args --unset=TAPBACK_FAKE_IMSG_SCRIPT)
endif()

set(_test_args "")
if(DEFINED TEST_ARGS AND NOT "${TEST_ARGS}" STREQUAL "")
    set(_test_args ${TEST_ARGS})
endif()

execute_process(
    COMMAND "${CMAKE_COMMAND}" -E env ${_env_args} "${BINARY}" ${_test_args}
    RESULT_VARIABLE _rc
)

if(_workdir)
    file(REMOVE_RECURSE "${_workdir}")
endif()

if(NOT _rc MATCHES "^0$")
    message(FATAL_ERROR "${BINARY} failed (result=${_rc})")
endif()
