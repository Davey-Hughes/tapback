#pragma once

#include "tapback_ffi.hpp"

#include <optional>

// Abstracts the session backend so SessionBridge tests run deterministically in memory.
class SessionPort {
public:
    virtual ~SessionPort() = default;

    virtual void send(tapback_ffi::Action action) = 0;
    virtual std::optional<tapback_ffi::Event> nextEvent() = 0;
    virtual void close() = 0;
};
