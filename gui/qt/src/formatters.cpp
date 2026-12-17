#include "formatters.h"
#include "overloaded.h"

#include <QDate>
#include <QLocale>
#include <QTimeZone>
#include <QtGlobal>

#include <algorithm>
#include <array>
#include <cstdint>
#include <limits>
#include <variant>

namespace tapback::fmt {

namespace {

// Collapse control characters (newlines, tabs) to spaces so single-line labels never break layout.
QString oneLine(const QString &text) {
    QString out = text;
    for (QChar &ch : out) {
        if (ch.category() == QChar::Other_Control) {
            ch = QLatin1Char(' ');
        }
    }
    return out;
}

QString oneLine(const std::string &text) { return oneLine(QString::fromStdString(text)); }

QString formatTenths(uint64_t bytes, uint64_t tenth, const QString &unit) {
    const uint64_t half = tenth / 2;
    const uint64_t count = (bytes > std::numeric_limits<uint64_t>::max() - half)
                               ? (std::numeric_limits<uint64_t>::max() / tenth)
                               : ((bytes + half) / tenth);
    return QStringLiteral("%1.%2 %3").arg(count / 10).arg(count % 10).arg(unit);
}

QString reactionGlyph(const std::string &kind) {
    if (kind == "love") {
        return QStringLiteral("❤");
    }
    if (kind == "like") {
        return QStringLiteral("👍");
    }
    if (kind == "dislike") {
        return QStringLiteral("👎");
    }
    if (kind == "laugh") {
        return QStringLiteral("😂");
    }
    if (kind == "emphasis") {
        return QStringLiteral("‼");
    }
    if (kind == "question") {
        return QStringLiteral("❓");
    }
    return oneLine(kind);
}

QString formatFailReason(const tapback_ffi::FailReason &reason) {
    return std::visit(
        overloaded{
            [](const tapback_ffi::FailReason::kMissingMethod &m) {
                return QStringLiteral("imsg lacks %1, a method tapback needs").arg(oneLine(m.v1));
            },
            [](const tapback_ffi::FailReason::kIncompatible &i) {
                return QStringLiteral(
                           "imsg refused tapback's %1 request: it speaks another version")
                    .arg(oneLine(i.method));
            },
            [](const tapback_ffi::FailReason::kImsgNotFound &) {
                return QStringLiteral("imsg not found");
            },
            [](const tapback_ffi::FailReason::kSshNotFound &) {
                return QStringLiteral("ssh is not installed");
            },
            [](const tapback_ffi::FailReason::kSshRefused &s) {
                // ssh prints the actionable failure reason on its last non-empty stderr line.
                for (auto it = s.detail.rbegin(); it != s.detail.rend(); ++it) {
                    const QString trimmed = QString::fromStdString(*it).trimmed();
                    if (!trimmed.isEmpty()) {
                        return QStringLiteral("ssh failed: %1").arg(oneLine(trimmed));
                    }
                }
                return QStringLiteral("ssh could not connect");
            },
        },
        reason.get_variant());
}

} // namespace

QString formatChatTime(qint64 epochMs, const QDateTime &now) {
    const QDateTime dt = QDateTime::fromMSecsSinceEpoch(epochMs, now.timeZone());
    const QDate atDate = dt.date();
    const QDate today = now.date();
    const qint64 daysAgo = atDate.daysTo(today);

    if (daysAgo == 0) {
        return QLocale::c().toString(dt, QStringLiteral("HH:mm"));
    }
    if (daysAgo == 1) {
        return QStringLiteral("Yesterday");
    }
    if (daysAgo >= 2 && daysAgo <= 6) {
        return QLocale::c().toString(dt, QStringLiteral("ddd"));
    }
    if (atDate.year() == today.year()) {
        return QLocale::c().toString(dt, QStringLiteral("MMM d"));
    }
    return QLocale::c().toString(dt, QStringLiteral("MMM d, yyyy"));
}

QString formatDayHeader(qint64 epochMs, const QDateTime &now) {
    const QDateTime dt = QDateTime::fromMSecsSinceEpoch(epochMs, now.timeZone());
    const QDate atDate = dt.date();
    const QDate today = now.date();
    const qint64 daysAgo = atDate.daysTo(today);

    if (daysAgo == 0) {
        return QStringLiteral("Today");
    }
    if (daysAgo == 1) {
        return QStringLiteral("Yesterday");
    }
    if (atDate.year() == today.year()) {
        return QLocale::c().toString(dt, QStringLiteral("ddd, MMM d"));
    }
    return QLocale::c().toString(dt, QStringLiteral("ddd, MMM d, yyyy"));
}

QString formatTimeHeader(qint64 epochMs, bool includeDate, const QDateTime &now) {
    const QDateTime dt = QDateTime::fromMSecsSinceEpoch(epochMs, now.timeZone());
    const QString time = QLocale::c().toString(dt, QStringLiteral("HH:mm"));
    if (!includeDate) {
        return time;
    }
    const QString day = formatDayHeader(epochMs, now);
    if (day == QLatin1String("Today") || day == QLatin1String("Yesterday")) {
        return QStringLiteral("%1 %2").arg(day, time);
    }
    return QStringLiteral("%1 · %2").arg(day, time);
}

QString formatMessageTime(qint64 epochMs) {
    return QLocale::c().toString(QDateTime::fromMSecsSinceEpoch(epochMs), QStringLiteral("HH:mm"));
}

QString formatDeliveryStatus(const tapback_ffi::DeliveryStatus &status, const QDateTime &now) {
    return std::visit(overloaded{
                          [](const tapback_ffi::DeliveryStatus::kDelivered &) {
                              return QStringLiteral("Delivered");
                          },
                          [&now](const tapback_ffi::DeliveryStatus::kRead &read) {
                              if (!read.at.has_value()) {
                                  return QStringLiteral("Read");
                              }
                              const QDateTime dt =
                                  QDateTime::fromMSecsSinceEpoch(*read.at, now.timeZone());
                              const qint64 daysAgo = dt.date().daysTo(now.date());
                              if (daysAgo == 0) {
                                  return QStringLiteral("Read %1").arg(
                                      QLocale::c().toString(dt, QStringLiteral("HH:mm")));
                              }
                              if (daysAgo == 1) {
                                  return QStringLiteral("Read Yesterday");
                              }
                              return QStringLiteral("Read %1").arg(
                                  QLocale::c().toString(dt, QStringLiteral("MMM d")));
                          },
                          [](const tapback_ffi::DeliveryStatus::kSentAsSms &) {
                              return QStringLiteral("Sent as SMS");
                          },
                          [](const tapback_ffi::DeliveryStatus::kFailed &) {
                              return QStringLiteral("Not delivered");
                          },
                      },
                      status.get_variant());
}

QString formatSendState(tapback_ffi::SendState state) {
    switch (state) {
    case tapback_ffi::SendState::kUploading:
        return QStringLiteral("Uploading…");
    case tapback_ffi::SendState::kSending:
        return QStringLiteral("Sending…");
    case tapback_ffi::SendState::kSent:
        return QStringLiteral("Sent");
    case tapback_ffi::SendState::kNotSent:
        return QStringLiteral("Not sent");
    case tapback_ffi::SendState::kMaybeSent:
        return QStringLiteral("May not have sent — check your phone");
    }
    Q_UNREACHABLE();
}

QString formatFileSize(std::optional<uint64_t> bytes) {
    if (!bytes.has_value()) {
        return {};
    }
    const uint64_t b = *bytes;
    if (b < 1000) {
        return QStringLiteral("%1 B").arg(b);
    }
    if (b < 999500) {
        return QStringLiteral("%1 KB").arg((b + 500) / 1000);
    }
    if (b < 999950000) {
        return formatTenths(b, 100000, QStringLiteral("MB"));
    }
    return formatTenths(b, 100000000, QStringLiteral("GB"));
}

QString formatReactionLabel(const tapback_ffi::ReactionCount &reaction) {
    const QString glyph = reactionGlyph(reaction.kind);
    if (reaction.count <= 1) {
        return glyph;
    }
    return QStringLiteral("%1 %2").arg(glyph, QString::number(reaction.count));
}

QString formatLinkStatus(const tapback_ffi::LinkState &link, const QDateTime &now) {
    return std::visit(
        overloaded{
            [](const tapback_ffi::LinkState::kConnecting &) {
                return QStringLiteral("Connecting…");
            },
            [](const tapback_ffi::LinkState::kConnected &) { return QStringLiteral("Connected"); },
            [&now](const tapback_ffi::LinkState::kReconnecting &r) {
                if (r.retry_in == 0) {
                    return QStringLiteral("Reconnecting…");
                }
                constexpr uint64_t kMaxQint64 =
                    static_cast<uint64_t>(std::numeric_limits<qint64>::max());
                const qint64 offsetMs = static_cast<qint64>(std::min(r.retry_in, kMaxQint64));
                const QDateTime retryAt = now.addMSecs(offsetMs);
                return QStringLiteral("Reconnecting at %1")
                    .arg(QLocale::c().toString(retryAt, QStringLiteral("HH:mm:ss")));
            },
            [](const tapback_ffi::LinkState::kFailed &f) { return formatFailReason(f.reason); },
        },
        link.get_variant());
}

QString formatNotice(tapback_ffi::Notice notice) {
    switch (notice) {
    case tapback_ffi::Notice::kDatabaseUnavailable:
        return QStringLiteral("Database unreadable (Full Disk Access?)");
    case tapback_ffi::Notice::kSendBlocked:
        return QStringLiteral("Send lane blocked; restarting the link");
    case tapback_ffi::Notice::kContactsUnavailable:
        return QStringLiteral("Contact names did not load; showing handles");
    case tapback_ffi::Notice::kUploadFailed:
        return QStringLiteral("Attachment upload failed");
    }
    Q_UNREACHABLE();
}

QString formatAttachmentActivity(const QString &name, const tapback_ffi::AttachmentState &state) {
    const QString cleanName = oneLine(name);
    return std::visit(
        overloaded{
            [&cleanName](const tapback_ffi::AttachmentState::kFetching &f) {
                if (f.done == 0) {
                    return QStringLiteral("Opening %1…").arg(cleanName);
                }
                if (f.total.has_value() && *f.total > 0) {
                    const uint64_t total = *f.total;
                    uint64_t pct = 100;
                    if (f.done < total) {
                        if (f.done <= std::numeric_limits<uint64_t>::max() / 100) {
                            pct = (f.done * 100) / total;
                        } else {
                            pct =
                                static_cast<uint64_t>((static_cast<long double>(f.done) * 100.0L) /
                                                      static_cast<long double>(total));
                        }
                    }
                    return QStringLiteral("Copying %1 %2%").arg(cleanName, QString::number(pct));
                }
                return QStringLiteral("Copying %1 %2").arg(cleanName, formatFileSize(f.done));
            },
            [&cleanName](const tapback_ffi::AttachmentState::kOpened &) {
                return QStringLiteral("Opened %1").arg(cleanName);
            },
            [&cleanName](const tapback_ffi::AttachmentState::kFailed &f) {
                return QStringLiteral("%1: %2").arg(cleanName, oneLine(f.v1));
            },
        },
        state.get_variant());
}

QString avatarInitials(const QString &title) {
    QString trimmed = title.trimmed();
    const qsizetype at = trimmed.indexOf(QLatin1Char('@'));
    // Strip email domains so addresses derive initials from the local part.
    if (at > 0 && !trimmed.contains(QLatin1Char(' '))) {
        trimmed = trimmed.left(at);
    }

    QString first;
    QString last;
    bool inWord = false;
    bool hasDigit = false;
    const QList<uint> codePoints = trimmed.toUcs4();
    for (const uint cp : codePoints) {
        if (QChar::isLetter(cp)) {
            if (!inWord) {
                const char32_t c32 = static_cast<char32_t>(cp);
                const QString upper = QString::fromUcs4(&c32, 1).toUpper();
                if (first.isEmpty()) {
                    first = upper;
                } else {
                    last = upper;
                }
                inWord = true;
            }
        } else if (!QChar::isMark(cp)) {
            // Preserve inWord across NFD combining marks so decomposed letters stay one word.
            inWord = false;
            if (QChar::isDigit(cp)) {
                hasDigit = true;
            }
        }
    }

    if (!first.isEmpty()) {
        return last.isEmpty() ? first : first + last;
    }
    return hasDigit ? QStringLiteral("#") : QStringLiteral("?");
}

QColor avatarColor(const QString &key) {
    // FNV-1a 32-bit hash over UTF-8 bytes keeps avatar hues deterministic per key.
    uint32_t hash = 2166136261u;
    const QByteArray utf8 = key.toUtf8();
    for (const char raw : utf8) {
        hash ^= static_cast<uint8_t>(raw);
        hash *= 16777619u;
    }
    constexpr std::array<float, 10> kAvatarHues = {
        210.0f / 360.0f, 190.0f / 360.0f, 165.0f / 360.0f, 140.0f / 360.0f, 25.0f / 360.0f,
        350.0f / 360.0f, 320.0f / 360.0f, 275.0f / 360.0f, 240.0f / 360.0f, 40.0f / 360.0f,
    };
    const float hue = kAvatarHues[hash % kAvatarHues.size()];
    return QColor::fromHslF(hue, 0.42f, 0.46f).toRgb();
}

} // namespace tapback::fmt
