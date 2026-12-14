#include "ffi_session_port.h"

#include <QtGlobal>

#include <utility>

namespace {

template <typename Fn> AttachmentInspectResult callAttachmentHelper(Fn &&fn) {
    try {
        return {std::forward<Fn>(fn)(), QString()};
    } catch (const tapback_ffi::ffi_error::Message &err) {
        return {std::nullopt, QString::fromStdString(err.detail)};
    } catch (const tapback_ffi::FfiError &err) {
        return {std::nullopt, QString::fromUtf8(err.what())};
    }
}

} // namespace

FfiSessionPort::FfiSessionPort(std::shared_ptr<tapback_ffi::Session> session)
    : session_(std::move(session)) {
    Q_ASSERT(session_ != nullptr);
}

void FfiSessionPort::send(tapback_ffi::Action action) { session_->send(std::move(action)); }

std::optional<tapback_ffi::Event> FfiSessionPort::nextEvent() { return session_->next_event(); }

void FfiSessionPort::close() { session_->close(); }

AttachmentInspectResult FfiSessionPort::inspectAttachment(const std::string &path) {
    return callAttachmentHelper([&] { return tapback_ffi::inspect_attachment(path); });
}

AttachmentInspectResult FfiSessionPort::saveClipboardImage(const std::vector<uint8_t> &bytes,
                                                           const std::string &ext) {
    return callAttachmentHelper([&] { return tapback_ffi::save_clipboard_image(bytes, ext); });
}

bool FfiSessionPort::handlesMatch(const std::string &a, const std::string &b) const {
    return tapback_ffi::handles_match(a, b);
}

std::optional<std::string> FfiSessionPort::validateDirectHandle(const std::string &raw) const {
    return tapback_ffi::validate_direct_handle(raw);
}
