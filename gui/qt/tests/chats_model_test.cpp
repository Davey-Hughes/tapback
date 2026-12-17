#include "chats_model.h"
#include "offscreen_main.h"

#include <QAbstractItemModelTester>
#include <QColor>
#include <QDate>
#include <QDateTime>
#include <QHash>
#include <QSignalSpy>
#include <QTest>
#include <QTime>
#include <QTimeZone>

#include <cstdint>
#include <optional>
#include <string>
#include <vector>

namespace {

qint64 utcMs(int year, int month, int day, int hour, int minute) {
    return QDateTime(QDate(year, month, day), QTime(hour, minute), QTimeZone::utc())
        .toMSecsSinceEpoch();
}

tapback_ffi::ChatView makeChat(int64_t id, const std::string &guid, const std::string &title,
                               std::optional<int64_t> lastMessageAt, bool unread, bool isGroup,
                               bool knownContact, const std::string &searchTerms,
                               std::optional<std::string> lastMessagePreview = std::nullopt) {
    return tapback_ffi::ChatView{
        .id = id,
        .guid = guid,
        .title = title,
        .last_message_at = lastMessageAt,
        .last_message_preview = std::move(lastMessagePreview),
        .unread = unread,
        .is_group = isGroup,
        .known_contact = knownContact,
        .search_terms = searchTerms,
    };
}

std::vector<tapback_ffi::ChatView> sampleChats() {
    return {
        makeChat(1, "iMessage;-;+15555550101", "Alex Example", utcMs(2026, 12, 12, 15, 0), true,
                 false, true, "+15555550101 Alex Example", "On my way"),
        makeChat(2, "iMessage;+;chat000000000000001", "Weekend plans", utcMs(2026, 12, 11, 11, 0),
                 false, true, true, "+15555550102 sam@example.com", "Sam: Trailhead at 8?"),
        makeChat(3, "iMessage;-;unknown@example.com", "unknown@example.com",
                 utcMs(2026, 12, 8, 8, 0), true, false, false, "unknown@example.com", "You: OK"),
        makeChat(4, "iMessage;-;+15555550199", "Empty Chat", std::nullopt, false, false, false,
                 "+15555550199", std::nullopt),
    };
}

} // namespace

class ChatsModelTest : public QObject {
    Q_OBJECT

private slots:
    void exposesRolesOrderingAndDefaultProperties() {
        ChatsModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);

        QCOMPARE(model.count(), 0);
        QCOMPARE(model.totalCount(), 0);
        QVERIFY(!model.knownContactsOnly());
        QCOMPARE(model.filterText(), QString());
        QVERIFY(model.allChats().empty());
        QCOMPARE(model.rowForChatId(1), -1);
        QVERIFY(model.topChatIds(5).empty());
        QVERIFY(!model.data(QModelIndex(), ChatsModel::ChatIdRole).isValid());

        const QHash<int, QByteArray> roles = model.roleNames();
        QCOMPARE(roles.value(ChatsModel::ChatIdRole), QByteArrayLiteral("chatId"));
        QCOMPARE(roles.value(ChatsModel::GuidRole), QByteArrayLiteral("guid"));
        QCOMPARE(roles.value(ChatsModel::TitleRole), QByteArrayLiteral("title"));
        QCOMPARE(roles.value(ChatsModel::PreviewTextRole), QByteArrayLiteral("previewText"));
        QCOMPARE(roles.value(ChatsModel::TimeTextRole), QByteArrayLiteral("timeText"));
        QCOMPARE(roles.value(ChatsModel::UnreadRole), QByteArrayLiteral("unread"));
        QCOMPARE(roles.value(ChatsModel::IsGroupRole), QByteArrayLiteral("isGroup"));
        QCOMPARE(roles.value(ChatsModel::KnownContactRole), QByteArrayLiteral("knownContact"));
        QCOMPARE(roles.value(ChatsModel::SearchTermsRole), QByteArrayLiteral("searchTerms"));
        QCOMPARE(roles.value(ChatsModel::AvatarInitialsRole), QByteArrayLiteral("avatarInitials"));
        QCOMPARE(roles.value(ChatsModel::AvatarColorRole), QByteArrayLiteral("avatarColor"));

        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        QSignalSpy countSpy(&model, &ChatsModel::countChanged);
        QSignalSpy totalSpy(&model, &ChatsModel::totalCountChanged);
        model.setChats(sampleChats(), now);

        QCOMPARE(countSpy.count(), 1);
        QCOMPARE(totalSpy.count(), 1);
        QCOMPARE(model.count(), 4);
        QCOMPARE(model.totalCount(), 4);
        QCOMPARE(model.allChats().size(), size_t(4));
        QCOMPARE(model.rowCount(model.index(0, 0)), 0);
        QVERIFY(!model.data(model.index(0, 0), Qt::UserRole + 999).isValid());

        const QModelIndex row0 = model.index(0, 0);
        QCOMPARE(row0.data(ChatsModel::ChatIdRole).toLongLong(), 1);
        QCOMPARE(row0.data(ChatsModel::GuidRole).toString(),
                 QStringLiteral("iMessage;-;+15555550101"));
        QCOMPARE(row0.data(ChatsModel::TitleRole).toString(), QStringLiteral("Alex Example"));
        QCOMPARE(row0.data(Qt::DisplayRole).toString(), QStringLiteral("Alex Example"));
        QCOMPARE(row0.data(ChatsModel::PreviewTextRole).toString(), QStringLiteral("On my way"));
        QCOMPARE(row0.data(ChatsModel::TimeTextRole).toString(), QStringLiteral("15:00"));
        QCOMPARE(row0.data(ChatsModel::UnreadRole).toBool(), true);
        QCOMPARE(row0.data(ChatsModel::IsGroupRole).toBool(), false);
        QCOMPARE(row0.data(ChatsModel::KnownContactRole).toBool(), true);
        QCOMPARE(row0.data(ChatsModel::SearchTermsRole).toString(),
                 QStringLiteral("+15555550101 Alex Example"));
        QCOMPARE(row0.data(ChatsModel::AvatarInitialsRole).toString(), QStringLiteral("AE"));
        const QColor row0Color = row0.data(ChatsModel::AvatarColorRole).value<QColor>();
        QVERIFY(row0Color.isValid());
        QCOMPARE(row0Color.alpha(), 255);

        const QModelIndex row1 = model.index(1, 0);
        QCOMPARE(row1.data(ChatsModel::ChatIdRole).toLongLong(), 2);
        QCOMPARE(row1.data(ChatsModel::PreviewTextRole).toString(),
                 QStringLiteral("Sam: Trailhead at 8?"));
        QCOMPARE(row1.data(ChatsModel::AvatarInitialsRole).toString(), QStringLiteral("WP"));
        QCOMPARE(row1.data(ChatsModel::TimeTextRole).toString(), QStringLiteral("Yesterday"));
        QCOMPARE(row1.data(ChatsModel::UnreadRole).toBool(), false);
        QCOMPARE(row1.data(ChatsModel::IsGroupRole).toBool(), true);
        QCOMPARE(row1.data(ChatsModel::KnownContactRole).toBool(), true);

        const QModelIndex row2 = model.index(2, 0);
        QCOMPARE(row2.data(ChatsModel::ChatIdRole).toLongLong(), 3);
        QCOMPARE(row2.data(ChatsModel::PreviewTextRole).toString(), QStringLiteral("You: OK"));
        QCOMPARE(row2.data(ChatsModel::AvatarInitialsRole).toString(), QStringLiteral("U"));
        QCOMPARE(row2.data(ChatsModel::TimeTextRole).toString(), QStringLiteral("Tue"));
        QCOMPARE(row2.data(ChatsModel::UnreadRole).toBool(), true);
        QCOMPARE(row2.data(ChatsModel::KnownContactRole).toBool(), false);

        const QModelIndex row3 = model.index(3, 0);
        QCOMPARE(row3.data(ChatsModel::ChatIdRole).toLongLong(), 4);
        QCOMPARE(row3.data(ChatsModel::PreviewTextRole).toString(), QString());
        QCOMPARE(row3.data(ChatsModel::AvatarInitialsRole).toString(), QStringLiteral("EC"));
        QCOMPARE(row3.data(ChatsModel::TimeTextRole).toString(), QString());

        QCOMPARE(model.rowForChatId(1), 0);
        QCOMPARE(model.rowForChatId(2), 1);
        QCOMPARE(model.rowForChatId(3), 2);
        QCOMPARE(model.rowForChatId(4), 3);
        QCOMPARE(model.rowForChatId(999), -1);

        QCOMPARE(model.topChatIds(0), (std::vector<int64_t>{}));
        QCOMPARE(model.topChatIds(2), (std::vector<int64_t>{1, 2}));
        QCOMPARE(model.topChatIds(10), (std::vector<int64_t>{1, 2, 3, 4}));
    }

    void filtersKnownContactsAndCaseInsensitiveSearch() {
        ChatsModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        model.setChats(sampleChats(), now);

        QSignalSpy knownSpy(&model, &ChatsModel::knownContactsOnlyChanged);
        QSignalSpy countSpy(&model, &ChatsModel::countChanged);

        model.setKnownContactsOnly(true);
        QCOMPARE(knownSpy.count(), 1);
        QCOMPARE(countSpy.count(), 1);
        QVERIFY(model.knownContactsOnly());
        QCOMPARE(model.count(), 2);
        QCOMPARE(model.totalCount(), 4);
        QCOMPARE(model.rowForChatId(1), 0);
        QCOMPARE(model.rowForChatId(2), 1);
        QCOMPARE(model.rowForChatId(3), -1);
        QCOMPARE(model.rowForChatId(4), -1);
        QCOMPARE(model.topChatIds(5), (std::vector<int64_t>{1, 2}));

        // Setting the same flag again is a no-op.
        model.setKnownContactsOnly(true);
        QCOMPARE(knownSpy.count(), 1);
        QCOMPARE(countSpy.count(), 1);

        model.setKnownContactsOnly(false);
        QCOMPARE(knownSpy.count(), 2);
        QCOMPARE(model.count(), 4);

        QSignalSpy filterSpy(&model, &ChatsModel::filterTextChanged);
        model.setFilterText(QStringLiteral("SAM@EXAMPLE"));
        QCOMPARE(filterSpy.count(), 1);
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.totalCount(), 4);
        QCOMPARE(model.rowForChatId(2), 0);
        QCOMPARE(model.rowForChatId(1), -1);
        QCOMPARE(model.topChatIds(5), (std::vector<int64_t>{2}));

        model.setFilterText(QStringLiteral("  alex  "));
        QCOMPARE(filterSpy.count(), 2);
        QCOMPARE(model.filterText(), QStringLiteral("  alex  "));
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.rowForChatId(1), 0);

        model.setFilterText(QStringLiteral("5550199"));
        QCOMPARE(filterSpy.count(), 3);
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.rowForChatId(4), 0);

        // Repeat filter text is a no-op.
        model.setFilterText(QStringLiteral("5550199"));
        QCOMPARE(filterSpy.count(), 3);

        // Combining knownContactsOnly with search filters out unknown match.
        model.setKnownContactsOnly(true);
        QCOMPARE(model.count(), 0);
        QCOMPARE(model.rowForChatId(4), -1);

        model.setFilterText(QString());
        model.setKnownContactsOnly(false);
        QCOMPARE(model.count(), 4);
    }

    void updatesRowsIncrementallyAndMaintainsRowForChatId() {
        ChatsModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        model.setChats(sampleChats(), now);

        QSignalSpy resetSpy(&model, &QAbstractItemModel::modelReset);
        QSignalSpy dataSpy(&model, &QAbstractItemModel::dataChanged);
        QSignalSpy countSpy(&model, &ChatsModel::countChanged);
        QSignalSpy totalSpy(&model, &ChatsModel::totalCountChanged);

        // Same visible IDs in the same order: emits coalesced dataChanged without modelReset.
        auto updated = sampleChats();
        updated[0].unread = false;
        updated[0].last_message_at = utcMs(2026, 12, 12, 15, 29);
        updated[1].unread = true;
        model.setChats(updated, now);

        QCOMPARE(resetSpy.count(), 0);
        QCOMPARE(countSpy.count(), 0);
        QCOMPARE(totalSpy.count(), 0);
        QCOMPARE(dataSpy.count(), 1);
        QCOMPARE(dataSpy.at(0).at(0).toModelIndex().row(), 0);
        QCOMPARE(dataSpy.at(0).at(1).toModelIndex().row(), 1);
        QCOMPARE(model.rowForChatId(1), 0);
        QCOMPARE(model.index(0, 0).data(ChatsModel::UnreadRole).toBool(), false);
        QCOMPARE(model.index(0, 0).data(ChatsModel::TimeTextRole).toString(),
                 QStringLiteral("15:29"));

        // Identical update emits no signals.
        model.setChats(updated, now);
        QCOMPARE(dataSpy.count(), 1);
        QCOMPARE(resetSpy.count(), 0);

        // Updating only last_message_preview emits dataChanged in place without resetting.
        updated[3].last_message_preview = "Arrived now";
        model.setChats(updated, now);
        QCOMPARE(resetSpy.count(), 0);
        QCOMPARE(dataSpy.count(), 2);
        QCOMPARE(dataSpy.at(1).at(0).toModelIndex().row(), 3);
        QCOMPARE(dataSpy.at(1).at(1).toModelIndex().row(), 3);
        QCOMPARE(model.index(3, 0).data(ChatsModel::PreviewTextRole).toString(),
                 QStringLiteral("Arrived now"));

        // Reordering visible IDs resets model and updates rowForChatId.
        std::vector<tapback_ffi::ChatView> reordered = {updated[2], updated[0], updated[1],
                                                        updated[3]};
        model.setChats(reordered, now);
        QCOMPARE(resetSpy.count(), 1);
        QCOMPARE(model.rowForChatId(3), 0);
        QCOMPARE(model.rowForChatId(1), 1);
        QCOMPARE(model.rowForChatId(2), 2);
        QCOMPARE(model.rowForChatId(4), 3);

        // Clearing emits reset and count/totalCount changes.
        model.setChats({}, now);
        QCOMPARE(resetSpy.count(), 2);
        QCOMPARE(countSpy.count(), 1);
        QCOMPARE(totalSpy.count(), 1);
        QCOMPARE(model.count(), 0);
        QCOMPARE(model.totalCount(), 0);
        QCOMPARE(model.rowForChatId(1), -1);
    }

    void prioritizesPrefetchChatIds() {
        ChatsModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        QVERIFY(model.prefetchChatIds(0, 5, 4).empty());

        std::vector<tapback_ffi::ChatView> chats;
        // Rows 0..9 with unread rows at 1, 5, 8.
        for (int i = 0; i < 10; ++i) {
            const bool unread = (i == 1 || i == 5 || i == 8);
            chats.push_back(makeChat(100 + i, "iMessage;-;+1555555010" + std::to_string(i),
                                     "Contact " + std::to_string(i), utcMs(2026, 12, 12, 15, i),
                                     unread, false, true, "Contact"));
        }
        model.setChats(std::move(chats), now);

        QVERIFY(model.prefetchChatIds(0, 5, 0).empty());

        // Window [3, 3 + 2 + 4) = [3, 9): unread in window are 5, 8; remaining in window are
        // 3, 4, 6, 7; then fills from index 0: 0, 1, 2, 9.
        QCOMPARE(model.prefetchChatIds(3, 2, 10),
                 (std::vector<int64_t>{105, 108, 103, 104, 106, 107, 100, 101, 102, 109}));

        // Respects limit while keeping unread priority.
        QCOMPARE(model.prefetchChatIds(3, 2, 4), (std::vector<int64_t>{105, 108, 103, 104}));

        // Negative firstVisibleRow and oversized limit clamp cleanly.
        QCOMPARE(model.prefetchChatIds(-2, 4, 20),
                 (std::vector<int64_t>{101, 105, 100, 102, 103, 104, 106, 107, 108, 109}));

        // Past-end firstVisibleRow or non-positive visibleCount falls back from index 0.
        QCOMPARE(model.prefetchChatIds(50, 3, 3), (std::vector<int64_t>{100, 101, 102}));
        QCOMPARE(model.prefetchChatIds(3, 0, 3), (std::vector<int64_t>{100, 101, 102}));
        QCOMPARE(model.prefetchChatIds(3, -5, 3), (std::vector<int64_t>{100, 101, 102}));
    }
};

TAPBACK_OFFSCREEN_TEST_MAIN(ChatsModelTest)
#include "chats_model_test.moc"
