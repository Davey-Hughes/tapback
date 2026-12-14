#include "ffi_session_port.h"

#include <QtGlobal>

#include <utility>

FfiSessionPort::FfiSessionPort(std::shared_ptr<tapback_ffi::Session> session)
    : session_(std::move(session)) {
    Q_ASSERT(session_ != nullptr);
}

void FfiSessionPort::send(tapback_ffi::Action action) { session_->send(std::move(action)); }

std::optional<tapback_ffi::Event> FfiSessionPort::nextEvent() { return session_->next_event(); }

void FfiSessionPort::close() { session_->close(); }
