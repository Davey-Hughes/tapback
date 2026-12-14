#pragma once

#include "tapback_ffi.hpp"

#include <QDateTime>
#include <QString>

#include <cstdint>
#include <optional>

namespace tapback::fmt {

QString formatChatTime(qint64 epochMs, const QDateTime &now);
QString formatDayHeader(qint64 epochMs, const QDateTime &now);
QString formatMessageTime(qint64 epochMs);
QString formatDeliveryStatus(const tapback_ffi::DeliveryStatus &status, const QDateTime &now);
QString formatSendState(tapback_ffi::SendState state);
QString formatFileSize(std::optional<uint64_t> bytes);
QString formatReactionLabel(const tapback_ffi::ReactionCount &reaction);
QString formatLinkStatus(const tapback_ffi::LinkState &link, const QDateTime &now);
QString formatNotice(tapback_ffi::Notice notice);
QString formatAttachmentActivity(const QString &name, const tapback_ffi::AttachmentState &state);

} // namespace tapback::fmt
