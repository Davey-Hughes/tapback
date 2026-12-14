#pragma once

#include "tapback_ffi.hpp"

#include <QString>

#include <cstdint>
#include <optional>
#include <string>
#include <vector>

struct AttachmentInspectResult {
    std::optional<tapback_ffi::StagedAttachmentInfo> info;
    QString error;
};

// Abstracts the session backend so SessionBridge tests run deterministically in memory.
class SessionPort {
public:
    virtual ~SessionPort() = default;

    virtual void send(tapback_ffi::Action action) = 0;
    virtual std::optional<tapback_ffi::Event> nextEvent() = 0;
    virtual void close() = 0;
    virtual AttachmentInspectResult inspectAttachment(const std::string &path) = 0;
    virtual AttachmentInspectResult saveClipboardImage(const std::vector<uint8_t> &bytes,
                                                       const std::string &ext) = 0;
    virtual bool handlesMatch(const std::string &a, const std::string &b) const = 0;
    virtual std::optional<std::string> validateDirectHandle(const std::string &raw) const = 0;
};
