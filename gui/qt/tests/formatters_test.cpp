#include "formatters.h"
#include "offscreen_main.h"

#include <QColor>
#include <QDate>
#include <QDateTime>
#include <QTest>
#include <QTime>
#include <QTimeZone>

#include <cstdint>
#include <limits>
#include <optional>
#include <string>
#include <vector>

namespace {

qint64 utcMs(int year, int month, int day, int hour, int minute, int second = 0) {
    return QDateTime(QDate(year, month, day), QTime(hour, minute, second), QTimeZone::utc())
        .toMSecsSinceEpoch();
}

} // namespace

class FormattersTest : public QObject {
    Q_OBJECT

private slots:
    void formatsChatTimeAcrossRanges() {
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());

        QCOMPARE(tapback::fmt::formatChatTime(utcMs(2026, 12, 12, 9, 5), now),
                 QStringLiteral("09:05"));
        QCOMPARE(tapback::fmt::formatChatTime(utcMs(2026, 12, 11, 23, 59), now),
                 QStringLiteral("Yesterday"));
        QCOMPARE(tapback::fmt::formatChatTime(utcMs(2026, 12, 10, 12, 0), now),
                 QStringLiteral("Thu"));
        QCOMPARE(tapback::fmt::formatChatTime(utcMs(2026, 12, 6, 0, 1), now),
                 QStringLiteral("Sun"));
        QCOMPARE(tapback::fmt::formatChatTime(utcMs(2026, 12, 5, 23, 59), now),
                 QStringLiteral("Dec 5"));
        QCOMPARE(tapback::fmt::formatChatTime(utcMs(2026, 1, 3, 10, 0), now),
                 QStringLiteral("Jan 3"));
        QCOMPARE(tapback::fmt::formatChatTime(utcMs(2025, 12, 31, 18, 0), now),
                 QStringLiteral("Dec 31, 2025"));
        QCOMPARE(tapback::fmt::formatChatTime(utcMs(2026, 12, 13, 8, 0), now),
                 QStringLiteral("Dec 13"));
        QCOMPARE(tapback::fmt::formatChatTime(utcMs(2027, 1, 1, 8, 0), now),
                 QStringLiteral("Jan 1, 2027"));
    }

    void formatsDayHeaderAcrossRanges() {
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());

        QCOMPARE(tapback::fmt::formatDayHeader(utcMs(2026, 12, 12, 0, 1), now),
                 QStringLiteral("Today"));
        QCOMPARE(tapback::fmt::formatDayHeader(utcMs(2026, 12, 11, 23, 59), now),
                 QStringLiteral("Yesterday"));
        QCOMPARE(tapback::fmt::formatDayHeader(utcMs(2026, 12, 10, 12, 0), now),
                 QStringLiteral("Thu, Dec 10"));
        QCOMPARE(tapback::fmt::formatDayHeader(utcMs(2026, 1, 3, 12, 0), now),
                 QStringLiteral("Sat, Jan 3"));
        QCOMPARE(tapback::fmt::formatDayHeader(utcMs(2025, 12, 31, 12, 0), now),
                 QStringLiteral("Wed, Dec 31, 2025"));
        QCOMPARE(tapback::fmt::formatDayHeader(utcMs(2026, 12, 13, 12, 0), now),
                 QStringLiteral("Sun, Dec 13"));
    }

    void formatsMessageTimeInLocalZone() {
        const qint64 morning = QDateTime(QDate(2026, 12, 12), QTime(8, 5)).toMSecsSinceEpoch();
        const qint64 night = QDateTime(QDate(2026, 12, 12), QTime(23, 59)).toMSecsSinceEpoch();

        QCOMPARE(tapback::fmt::formatMessageTime(morning), QStringLiteral("08:05"));
        QCOMPARE(tapback::fmt::formatMessageTime(night), QStringLiteral("23:59"));
    }

    void formatsAllDeliveryStatuses() {
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());

        QCOMPARE(
            tapback::fmt::formatDeliveryStatus(
                tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kDelivered{std::nullopt}},
                now),
            QStringLiteral("Delivered"));
        QCOMPARE(tapback::fmt::formatDeliveryStatus(
                     tapback_ffi::DeliveryStatus{
                         tapback_ffi::DeliveryStatus::kDelivered{utcMs(2026, 12, 12, 14, 0)}},
                     now),
                 QStringLiteral("Delivered"));
        QCOMPARE(
            tapback::fmt::formatDeliveryStatus(
                tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kRead{std::nullopt}}, now),
            QStringLiteral("Read"));
        QCOMPARE(tapback::fmt::formatDeliveryStatus(
                     tapback_ffi::DeliveryStatus{
                         tapback_ffi::DeliveryStatus::kRead{utcMs(2026, 12, 12, 14, 7)}},
                     now),
                 QStringLiteral("Read 14:07"));
        QCOMPARE(tapback::fmt::formatDeliveryStatus(
                     tapback_ffi::DeliveryStatus{
                         tapback_ffi::DeliveryStatus::kRead{utcMs(2026, 12, 11, 22, 10)}},
                     now),
                 QStringLiteral("Read Yesterday"));
        QCOMPARE(tapback::fmt::formatDeliveryStatus(
                     tapback_ffi::DeliveryStatus{
                         tapback_ffi::DeliveryStatus::kRead{utcMs(2026, 12, 5, 10, 0)}},
                     now),
                 QStringLiteral("Read Dec 5"));
        QCOMPARE(tapback::fmt::formatDeliveryStatus(
                     tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kSentAsSms{}}, now),
                 QStringLiteral("Sent as SMS"));
        QCOMPARE(tapback::fmt::formatDeliveryStatus(
                     tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kFailed{}}, now),
                 QStringLiteral("Not delivered"));
    }

    void formatsAllSendStates() {
        QCOMPARE(tapback::fmt::formatSendState(tapback_ffi::SendState::kUploading),
                 QStringLiteral("Uploading…"));
        QCOMPARE(tapback::fmt::formatSendState(tapback_ffi::SendState::kSending),
                 QStringLiteral("Sending…"));
        QCOMPARE(tapback::fmt::formatSendState(tapback_ffi::SendState::kSent),
                 QStringLiteral("Sent"));
        QCOMPARE(tapback::fmt::formatSendState(tapback_ffi::SendState::kNotSent),
                 QStringLiteral("Not sent"));
        QCOMPARE(tapback::fmt::formatSendState(tapback_ffi::SendState::kMaybeSent),
                 QStringLiteral("May not have sent — check your phone"));
    }

    void formatsFileSizesInDecimalUnits() {
        QCOMPARE(tapback::fmt::formatFileSize(std::nullopt), QString());
        QCOMPARE(tapback::fmt::formatFileSize(0), QStringLiteral("0 B"));
        QCOMPARE(tapback::fmt::formatFileSize(999), QStringLiteral("999 B"));
        QCOMPARE(tapback::fmt::formatFileSize(1000), QStringLiteral("1 KB"));
        QCOMPARE(tapback::fmt::formatFileSize(120000), QStringLiteral("120 KB"));
        QCOMPARE(tapback::fmt::formatFileSize(999499), QStringLiteral("999 KB"));
        QCOMPARE(tapback::fmt::formatFileSize(999500), QStringLiteral("1.0 MB"));
        QCOMPARE(tapback::fmt::formatFileSize(2149999), QStringLiteral("2.1 MB"));
        QCOMPARE(tapback::fmt::formatFileSize(999949999), QStringLiteral("999.9 MB"));
        QCOMPARE(tapback::fmt::formatFileSize(999950000), QStringLiteral("1.0 GB"));
        QCOMPARE(tapback::fmt::formatFileSize(1500000000), QStringLiteral("1.5 GB"));
        QCOMPARE(tapback::fmt::formatFileSize(std::numeric_limits<uint64_t>::max()),
                 QStringLiteral("18446744073.7 GB"));
    }

    void formatsStandardAndCustomReactions() {
        QCOMPARE(tapback::fmt::formatReactionLabel({"love", 1, false}), QStringLiteral("❤"));
        QCOMPARE(tapback::fmt::formatReactionLabel({"love", 2, true}), QStringLiteral("❤ 2"));
        QCOMPARE(tapback::fmt::formatReactionLabel({"like", 1, true}), QStringLiteral("👍"));
        QCOMPARE(tapback::fmt::formatReactionLabel({"like", 3, false}), QStringLiteral("👍 3"));
        QCOMPARE(tapback::fmt::formatReactionLabel({"dislike", 1, false}), QStringLiteral("👎"));
        QCOMPARE(tapback::fmt::formatReactionLabel({"laugh", 4, false}), QStringLiteral("😂 4"));
        QCOMPARE(tapback::fmt::formatReactionLabel({"emphasis", 1, false}), QStringLiteral("‼"));
        QCOMPARE(tapback::fmt::formatReactionLabel({"question", 2, false}), QStringLiteral("❓ 2"));
        QCOMPARE(tapback::fmt::formatReactionLabel({"🎉", 1, false}), QStringLiteral("🎉"));
        QCOMPARE(tapback::fmt::formatReactionLabel({"🎉", 5, true}), QStringLiteral("🎉 5"));
        QCOMPARE(tapback::fmt::formatReactionLabel({"🔥\n", 1, false}), QStringLiteral("🔥 "));
        QCOMPARE(tapback::fmt::formatReactionLabel({"%2", 3, false}), QStringLiteral("%2 3"));
    }

    void formatsAllLinkStatesAndFailReasons() {
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30, 10), QTimeZone::utc());

        QCOMPARE(tapback::fmt::formatLinkStatus(
                     tapback_ffi::LinkState{tapback_ffi::LinkState::kConnecting{}}, now),
                 QStringLiteral("Connecting…"));
        QCOMPARE(tapback::fmt::formatLinkStatus(
                     tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}, now),
                 QStringLiteral("Connected"));
        QCOMPARE(tapback::fmt::formatLinkStatus(
                     tapback_ffi::LinkState{tapback_ffi::LinkState::kReconnecting{1, 5000}}, now),
                 QStringLiteral("Reconnecting at 15:30:15"));
        QCOMPARE(tapback::fmt::formatLinkStatus(
                     tapback_ffi::LinkState{tapback_ffi::LinkState::kReconnecting{2, 0}}, now),
                 QStringLiteral("Reconnecting…"));

        QCOMPARE(tapback::fmt::formatLinkStatus(
                     tapback_ffi::LinkState{tapback_ffi::LinkState::kFailed{
                         tapback_ffi::FailReason{tapback_ffi::FailReason::kMissingMethod{"send"}}}},
                     now),
                 QStringLiteral("imsg lacks send, a method tapback needs"));
        QCOMPARE(
            tapback::fmt::formatLinkStatus(
                tapback_ffi::LinkState{tapback_ffi::LinkState::kFailed{
                    tapback_ffi::FailReason{tapback_ffi::FailReason::kIncompatible{"chats.list"}}}},
                now),
            QStringLiteral("imsg refused tapback's chats.list request: it speaks another version"));
        QCOMPARE(tapback::fmt::formatLinkStatus(
                     tapback_ffi::LinkState{tapback_ffi::LinkState::kFailed{
                         tapback_ffi::FailReason{tapback_ffi::FailReason::kImsgNotFound{}}}},
                     now),
                 QStringLiteral("imsg not found"));
        QCOMPARE(tapback::fmt::formatLinkStatus(
                     tapback_ffi::LinkState{tapback_ffi::LinkState::kFailed{
                         tapback_ffi::FailReason{tapback_ffi::FailReason::kSshNotFound{}}}},
                     now),
                 QStringLiteral("ssh is not installed"));
        QCOMPARE(tapback::fmt::formatLinkStatus(
                     tapback_ffi::LinkState{tapback_ffi::LinkState::kFailed{
                         tapback_ffi::FailReason{tapback_ffi::FailReason::kSshRefused{
                             {"first line", "  Permission denied  ", "   "}}}}},
                     now),
                 QStringLiteral("ssh failed: Permission denied"));
        QCOMPARE(tapback::fmt::formatLinkStatus(
                     tapback_ffi::LinkState{tapback_ffi::LinkState::kFailed{
                         tapback_ffi::FailReason{tapback_ffi::FailReason::kSshRefused{{}}}}},
                     now),
                 QStringLiteral("ssh could not connect"));
    }

    void formatsAllNotices() {
        QCOMPARE(tapback::fmt::formatNotice(tapback_ffi::Notice::kDatabaseUnavailable),
                 QStringLiteral("Database unreadable (Full Disk Access?)"));
        QCOMPARE(tapback::fmt::formatNotice(tapback_ffi::Notice::kSendBlocked),
                 QStringLiteral("Send lane blocked; restarting the link"));
        QCOMPARE(tapback::fmt::formatNotice(tapback_ffi::Notice::kContactsUnavailable),
                 QStringLiteral("Contact names did not load; showing handles"));
        QCOMPARE(tapback::fmt::formatNotice(tapback_ffi::Notice::kUploadFailed),
                 QStringLiteral("Attachment upload failed"));
    }

    void formatsAllAttachmentStates() {
        QCOMPARE(
            tapback::fmt::formatAttachmentActivity(
                QStringLiteral("photo.jpg"),
                tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{0, 1000}}),
            QStringLiteral("Opening photo.jpg…"));
        QCOMPARE(
            tapback::fmt::formatAttachmentActivity(
                QStringLiteral("photo.jpg"),
                tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{250, 1000}}),
            QStringLiteral("Copying photo.jpg 25%"));
        QCOMPARE(
            tapback::fmt::formatAttachmentActivity(
                QStringLiteral("my%20file.pdf"),
                tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{42, 100}}),
            QStringLiteral("Copying my%20file.pdf 42%"));
        QCOMPARE(
            tapback::fmt::formatAttachmentActivity(
                QStringLiteral("photo.jpg"),
                tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{1200, 1000}}),
            QStringLiteral("Copying photo.jpg 100%"));
        QCOMPARE(tapback::fmt::formatAttachmentActivity(
                     QStringLiteral("huge.bin"),
                     tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{
                         (std::numeric_limits<uint64_t>::max() / 2) + 1,
                         std::numeric_limits<uint64_t>::max()}}),
                 QStringLiteral("Copying huge.bin 50%"));
        QCOMPARE(tapback::fmt::formatAttachmentActivity(
                     QStringLiteral("photo.jpg"),
                     tapback_ffi::AttachmentState{
                         tapback_ffi::AttachmentState::kFetching{2000, std::nullopt}}),
                 QStringLiteral("Copying photo.jpg 2 KB"));
        QCOMPARE(
            tapback::fmt::formatAttachmentActivity(
                QStringLiteral("photo.jpg"),
                tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{2000, 0}}),
            QStringLiteral("Copying photo.jpg 2 KB"));
        QCOMPARE(tapback::fmt::formatAttachmentActivity(
                     QStringLiteral("photo.jpg"),
                     tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kOpened{}}),
                 QStringLiteral("Opened photo.jpg"));
        QCOMPARE(tapback::fmt::formatAttachmentActivity(
                     QStringLiteral("photo.jpg\n"),
                     tapback_ffi::AttachmentState{
                         tapback_ffi::AttachmentState::kFailed{"permission denied\ncheck disk"}}),
                 QStringLiteral("photo.jpg : permission denied check disk"));
    }

    void formatsAvatarInitials() {
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("Alex Example")),
                 QStringLiteral("AE"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("Weekend plans")),
                 QStringLiteral("WP"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("Sam")), QStringLiteral("S"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("sam@example.com")),
                 QStringLiteral("S"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("alex.smith@example.com")),
                 QStringLiteral("AS"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("+15555550101")), QStringLiteral("#"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("   ")), QStringLiteral("?"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("---")), QStringLiteral("?"));
        QCOMPARE(tapback::fmt::avatarInitials(QString()), QStringLiteral("?"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("🎉 Party")), QStringLiteral("P"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("🎉")), QStringLiteral("?"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("E\u0301lodie")), QStringLiteral("E"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("E\u0301lodie D\u0301upont")),
                 QStringLiteral("ED"));
        QCOMPARE(tapback::fmt::avatarInitials(QStringLiteral("\u0301")), QStringLiteral("?"));
    }

    void derivesDeterministicAvatarColors() {
        const QString firstGuid = QStringLiteral("iMessage;-;+15555550101");
        const QColor first = tapback::fmt::avatarColor(firstGuid);
        QVERIFY(first.isValid());
        QCOMPARE(first.alpha(), 255);
        QCOMPARE(tapback::fmt::avatarColor(firstGuid), first);
        QVERIFY(first.lightnessF() >= 0.35f && first.lightnessF() <= 0.55f);

        std::vector<QColor> palette;
        for (int i = 0; i < 12; ++i) {
            const QColor c =
                tapback::fmt::avatarColor(QStringLiteral("chat-%1@example.com").arg(i));
            QVERIFY(c.isValid());
            QCOMPARE(c.alpha(), 255);
            QVERIFY(c.lightnessF() >= 0.35f && c.lightnessF() <= 0.55f);
            if (std::find(palette.begin(), palette.end(), c) == palette.end()) {
                palette.push_back(c);
            }
        }
        QVERIFY(palette.size() >= 2);
    }

    void formatsTimeHeadersAcrossRanges() {
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        const QDateTime now2025(QDate(2025, 12, 12), QTime(15, 30), QTimeZone::utc());

        QCOMPARE(tapback::fmt::formatTimeHeader(utcMs(2026, 12, 12, 13, 14), true, now),
                 QStringLiteral("Today 13:14"));
        QCOMPARE(tapback::fmt::formatTimeHeader(utcMs(2026, 12, 11, 18, 40), true, now),
                 QStringLiteral("Yesterday 18:40"));
        QCOMPARE(tapback::fmt::formatTimeHeader(utcMs(2025, 12, 8, 9, 15), true, now2025),
                 QStringLiteral("Mon, Dec 8 · 09:15"));
        QCOMPARE(tapback::fmt::formatTimeHeader(utcMs(2026, 12, 8, 9, 15), true, now),
                 QStringLiteral("Tue, Dec 8 · 09:15"));
        QCOMPARE(tapback::fmt::formatTimeHeader(utcMs(2025, 12, 8, 9, 15), true, now),
                 QStringLiteral("Mon, Dec 8, 2025 · 09:15"));
        QCOMPARE(tapback::fmt::formatTimeHeader(utcMs(2026, 12, 12, 13, 45), false, now),
                 QStringLiteral("13:45"));
        QCOMPARE(tapback::fmt::formatTimeHeader(utcMs(2025, 12, 8, 13, 45), false, now),
                 QStringLiteral("13:45"));
    }
};

TAPBACK_OFFSCREEN_TEST_MAIN(FormattersTest)
#include "formatters_test.moc"
