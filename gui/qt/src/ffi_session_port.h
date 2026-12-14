#pragma once

#include "session_port.h"

#include <memory>

class FfiSessionPort final : public SessionPort {
public:
    explicit FfiSessionPort(std::shared_ptr<tapback_ffi::Session> session);

    void send(tapback_ffi::Action action) override;
    std::optional<tapback_ffi::Event> nextEvent() override;
    void close() override;

private:
    std::shared_ptr<tapback_ffi::Session> session_;
};
