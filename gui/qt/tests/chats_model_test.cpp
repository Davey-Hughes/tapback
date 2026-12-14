#include "chats_model.h"
#include "offscreen_main.h"

#include <QAbstractItemModelTester>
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
                               bool knownContact, const std::string &searchTerms) {
    return tapback_ffi::ChatView{
        .id = id,
        .guid = guid,
        .title = title,
        .last_message_at = lastMessageAt,
        .unread = unread,
        .is_group = isGroup,
        .known_contact = knownContact,
        .search_terms = searchTerms,
    };
}

std::vector<tapback_ffi::ChatView> sampleChats() {
    return {
        makeChat(1, "iMessage;-;+15555550101", "Alex Example", utcMs(2026, 12, 12, 15, 0), true,
                 false, true, "+15555550101 Alex Example"),
        makeChat(2, "iMessage;+;chat000000000000001", "Weekend plans", utcMs(2026, 12, 11, 11, 0),
                 false, true, true, "+15555550102 sam@example.com"),
        makeChat(3, "iMessage;-;unknown@example.com", "unknown@example.com",
                 utcMs(2026, 12, 8, 8, 0), true, false, false, "unknown@example.com"),
        makeChat(4, "iMessage;-;+15555550199", "Empty Chat", std::nullopt, false, false, false,
                 "+15555550199"),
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
        QCOMPARE(roles.value(ChatsModel::TimeTextRole), QByteArrayLiteral("timeText"));
        QCOMPARE(roles.value(ChatsModel::UnreadRole), QByteArrayLiteral("unread"));
        QCOMPARE(roles.value(ChatsModel::IsGroupRole), QByteArrayLiteral("isGroup"));
        QCOMPARE(roles.value(ChatsModel::KnownContactRole), QByteArrayLiteral("knownContact"));
        QCOMPARE(roles.value(ChatsModel::SearchTermsRole), QByteArrayLiteral("searchTerms"));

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
        QCOMPARE(row0.data(ChatsModel::TimeTextRole).toString(), QStringLiteral("15:00"));
        QCOMPARE(row0.data(ChatsModel::UnreadRole).toBool(), true);
        QCOMPARE(row0.data(ChatsModel::IsGroupRole).toBool(), false);
        QCOMPARE(row0.data(ChatsModel::KnownContactRole).toBool(), true);
        QCOMPARE(row0.data(ChatsModel::SearchTermsRole).toString(),
                 QStringLiteral("+15555550101 Alex Example"));

        const QModelIndex row1 = model.index(1, 0);
        QCOMPARE(row1.data(ChatsModel::ChatIdRole).toLongLong(), 2);
        QCOMPARE(row1.data(ChatsModel::TimeTextRole).toString(), QStringLiteral("Yesterday"));
        QCOMPARE(row1.data(ChatsModel::UnreadRole).toBool(), false);
        QCOMPARE(row1.data(ChatsModel::IsGroupRole).toBool(), true);
        QCOMPARE(row1.data(ChatsModel::KnownContactRole).toBool(), true);

        const QModelIndex row2 = model.index(2, 0);
        QCOMPARE(row2.data(ChatsModel::ChatIdRole).toLongLong(), 3);
        QCOMPARE(row2.data(ChatsModel::TimeTextRole).toString(), QStringLiteral("Tue"));
        QCOMPARE(row2.data(ChatsModel::UnreadRole).toBool(), true);
        QCOMPARE(row2.data(ChatsModel::KnownContactRole).toBool(), false);

        const QModelIndex row3 = model.index(3, 0);
        QCOMPARE(row3.data(ChatsModel::ChatIdRole).toLongLong(), 4);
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
};

TAPBACK_OFFSCREEN_TEST_MAIN(ChatsModelTest)
#include "chats_model_test.moc"
