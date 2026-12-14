#pragma once

#include "session_port.h"

#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <vector>

class FfiSessionPort final : public SessionPort {
public:
    explicit FfiSessionPort(std::shared_ptr<tapback_ffi::Session> session);

    void send(tapback_ffi::Action action) override;
    std::optional<tapback_ffi::Event> nextEvent() override;
    void close() override;
    AttachmentInspectResult inspectAttachment(const std::string &path) override;
    AttachmentInspectResult saveClipboardImage(const std::vector<uint8_t> &bytes,
                                               const std::string &ext) override;
    bool handlesMatch(const std::string &a, const std::string &b) const override;
    std::optional<std::string> validateDirectHandle(const std::string &raw) const override;

private:
    std::shared_ptr<tapback_ffi::Session> session_;
};
