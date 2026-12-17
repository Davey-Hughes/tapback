#include "new_chat_model.h"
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
                               std::optional<int64_t> lastMessageAt, bool isGroup,
                               const std::string &searchTerms) {
    return tapback_ffi::ChatView{
        .id = id,
        .guid = guid,
        .title = title,
        .last_message_at = lastMessageAt,
        .last_message_preview = std::nullopt,
        .unread = false,
        .is_group = isGroup,
        .known_contact = true,
        .search_terms = searchTerms,
    };
}

NewChatModel makeModel() {
    return NewChatModel(
        [](const std::string &a, const std::string &b) { return tapback_ffi::handles_match(a, b); },
        [](const std::string &raw) { return tapback_ffi::validate_direct_handle(raw); });
}

} // namespace

class NewChatModelTest : public QObject {
    Q_OBJECT

private slots:
    void excludesGroupChatsAndListsDirectChats() {
        NewChatModel model = makeModel();
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);

        QCOMPARE(model.count(), 0);
        QCOMPARE(model.query(), QString());
        QVERIFY(!model.targetAt(-1).has_value());
        QVERIFY(!model.targetAt(0).has_value());
        QVERIFY(!model.data(QModelIndex(), NewChatModel::TitleRole).isValid());

        const QHash<int, QByteArray> roles = model.roleNames();
        QCOMPARE(roles.value(NewChatModel::IsDirectRole), QByteArrayLiteral("isDirect"));
        QCOMPARE(roles.value(NewChatModel::ChatIdRole), QByteArrayLiteral("chatId"));
        QCOMPARE(roles.value(NewChatModel::TitleRole), QByteArrayLiteral("title"));
        QCOMPARE(roles.value(NewChatModel::SubtitleRole), QByteArrayLiteral("subtitle"));
        QCOMPARE(roles.value(NewChatModel::DirectToRole), QByteArrayLiteral("directTo"));

        const std::vector<tapback_ffi::ChatView> chats = {
            makeChat(1, "iMessage;-;+15555550101", "Alex Example", utcMs(2026, 12, 12, 15, 0),
                     false, "+15555550101 Alex Example"),
            makeChat(2, "iMessage;+;chat000000000000001", "Weekend plans",
                     utcMs(2026, 12, 11, 11, 0), true, "+15555550102 sam@example.com"),
            makeChat(3, "iMessage;-;+15555550103", "+15555550103", utcMs(2026, 12, 11, 9, 30),
                     false, "+15555550103"),
        };

        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        QSignalSpy countSpy(&model, &NewChatModel::countChanged);
        model.setChats(chats, now);

        QCOMPARE(countSpy.count(), 1);
        QCOMPARE(model.count(), 2);
        QCOMPARE(model.rowCount(model.index(0, 0)), 0);
        QVERIFY(!model.data(model.index(0, 0), Qt::UserRole + 999).isValid());

        const QModelIndex r0 = model.index(0, 0);
        QCOMPARE(r0.data(NewChatModel::IsDirectRole).toBool(), false);
        QCOMPARE(r0.data(NewChatModel::ChatIdRole).toLongLong(), 1);
        QCOMPARE(r0.data(NewChatModel::TitleRole).toString(), QStringLiteral("Alex Example"));
        QCOMPARE(r0.data(Qt::DisplayRole).toString(), QStringLiteral("Alex Example"));
        QCOMPARE(r0.data(NewChatModel::SubtitleRole).toString(), QStringLiteral("+15555550101"));
        QCOMPARE(r0.data(NewChatModel::DirectToRole).toString(), QString());

        const QModelIndex r1 = model.index(1, 0);
        QCOMPARE(r1.data(NewChatModel::IsDirectRole).toBool(), false);
        QCOMPARE(r1.data(NewChatModel::ChatIdRole).toLongLong(), 3);
        QCOMPARE(r1.data(NewChatModel::TitleRole).toString(), QStringLiteral("+15555550103"));
        QCOMPARE(r1.data(NewChatModel::SubtitleRole).toString(), QStringLiteral("Yesterday"));
        QCOMPARE(r1.data(NewChatModel::DirectToRole).toString(), QString());

        const auto target = model.targetAt(0);
        QVERIFY(target.has_value());
        QVERIFY(!target->isDirect);
        QCOMPARE(target->chatId, int64_t{1});
        QCOMPARE(target->directTo, QString());
    }

    void filtersByTitleSearchTermsAndHandle() {
        NewChatModel model = makeModel();
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);

        const std::vector<tapback_ffi::ChatView> chats = {
            makeChat(1, "iMessage;-;+15555550101", "Alex Example", utcMs(2026, 12, 12, 15, 0),
                     false, "+15555550101 Alex Example"),
            makeChat(2, "iMessage;-;sam@example.com", "Sam", utcMs(2026, 12, 11, 11, 0), false,
                     "Sam Acme Corp"),
            makeChat(3, "legacy-no-delimiter", "+15555550177", std::nullopt, false, ""),
        };
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        model.setChats(chats, now);

        QCOMPARE(model.index(2, 0).data(NewChatModel::SubtitleRole).toString(), QString());

        QSignalSpy querySpy(&model, &NewChatModel::queryChanged);
        model.setQuery(QStringLiteral("alex"));
        QCOMPARE(querySpy.count(), 1);
        QCOMPARE(model.query(), QStringLiteral("alex"));
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.index(0, 0).data(NewChatModel::ChatIdRole).toLongLong(), 1);

        // Repeat query is a no-op.
        model.setQuery(QStringLiteral("alex"));
        QCOMPARE(querySpy.count(), 1);

        // Match by search_terms.
        model.setQuery(QStringLiteral("acme"));
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.index(0, 0).data(NewChatModel::ChatIdRole).toLongLong(), 2);

        // Match by formatted phone against guid handle.
        model.setQuery(QStringLiteral("(555) 555-0101"));
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.index(0, 0).data(NewChatModel::ChatIdRole).toLongLong(), 1);

        // Fallback to chat.title when guid has no ";-;" delimiter.
        model.setQuery(QStringLiteral("(555) 555-0177"));
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.index(0, 0).data(NewChatModel::ChatIdRole).toLongLong(), 3);
    }

    void appendsStartDirectRowOnlyWhenUnmatchedAndValid() {
        NewChatModel model = makeModel();
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);

        const std::vector<tapback_ffi::ChatView> chats = {
            makeChat(1, "iMessage;-;+15555550101", "Alex Example", utcMs(2026, 12, 12, 15, 0),
                     false, "+15555550101 Alex Example"),
            makeChat(2, "iMessage;-;unit@example.com", "Unit 404", utcMs(2026, 12, 12, 14, 0),
                     false, "unit@example.com"),
        };
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        model.setChats(chats, now);

        // Unmatched valid phone offers direct row.
        model.setQuery(QStringLiteral("  +15555550199  "));
        QCOMPARE(model.count(), 1);
        const QModelIndex phoneDirect = model.index(0, 0);
        QCOMPARE(phoneDirect.data(NewChatModel::IsDirectRole).toBool(), true);
        QCOMPARE(phoneDirect.data(NewChatModel::ChatIdRole).toLongLong(), 0);
        QCOMPARE(phoneDirect.data(NewChatModel::TitleRole).toString(),
                 QStringLiteral("Start new chat with +15555550199"));
        QCOMPARE(phoneDirect.data(NewChatModel::SubtitleRole).toString(),
                 QStringLiteral("New 1:1 conversation"));
        QCOMPARE(phoneDirect.data(NewChatModel::DirectToRole).toString(),
                 QStringLiteral("+15555550199"));

        const auto directTarget = model.targetAt(0);
        QVERIFY(directTarget.has_value());
        QVERIFY(directTarget->isDirect);
        QCOMPARE(directTarget->chatId, int64_t{0});
        QCOMPARE(directTarget->directTo, QStringLiteral("+15555550199"));

        // Unmatched valid email offers direct row.
        model.setQuery(QStringLiteral("new@example.com"));
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.index(0, 0).data(NewChatModel::IsDirectRole).toBool(), true);
        QCOMPARE(model.index(0, 0).data(NewChatModel::TitleRole).toString(),
                 QStringLiteral("Start new chat with new@example.com"));
        QCOMPARE(model.index(0, 0).data(NewChatModel::DirectToRole).toString(),
                 QStringLiteral("new@example.com"));

        // Formatted phone matching Alex via guid handle suppresses duplicate direct row.
        model.setQuery(QStringLiteral("+1 (555) 555-0101"));
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.index(0, 0).data(NewChatModel::IsDirectRole).toBool(), false);
        QCOMPARE(model.index(0, 0).data(NewChatModel::ChatIdRole).toLongLong(), 1);

        // "Unit 404" with email guid does not false-match "404" as exact handle.
        model.setQuery(QStringLiteral("404"));
        QCOMPARE(model.count(), 2);
        QCOMPARE(model.index(0, 0).data(NewChatModel::IsDirectRole).toBool(), false);
        QCOMPARE(model.index(0, 0).data(NewChatModel::ChatIdRole).toLongLong(), 2);
        QCOMPARE(model.index(1, 0).data(NewChatModel::IsDirectRole).toBool(), true);
        QCOMPARE(model.index(1, 0).data(NewChatModel::TitleRole).toString(),
                 QStringLiteral("Start new chat with 404"));
        QCOMPARE(model.index(1, 0).data(NewChatModel::DirectToRole).toString(),
                 QStringLiteral("404"));

        // Invalid handle appends no direct row.
        model.setQuery(QStringLiteral("not a handle"));
        QCOMPARE(model.count(), 0);
        QVERIFY(!model.targetAt(0).has_value());
    }

    void updatesWhenChatsChange() {
        NewChatModel model = makeModel();
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);

        std::vector<tapback_ffi::ChatView> chats = {
            makeChat(1, "iMessage;-;+15555550101", "Alex Example", utcMs(2026, 12, 12, 15, 0),
                     false, "+15555550101 Alex Example"),
        };
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        model.setChats(chats, now);
        model.setQuery(QStringLiteral("+15555550199"));

        QCOMPARE(model.count(), 1);
        QCOMPARE(model.index(0, 0).data(NewChatModel::IsDirectRole).toBool(), true);
        QCOMPARE(model.index(0, 0).data(NewChatModel::DirectToRole).toString(),
                 QStringLiteral("+15555550199"));

        // Adding the real chat drops the duplicate direct row.
        chats.push_back(makeChat(10, "iMessage;-;+15555550199", "+15555550199",
                                 utcMs(2026, 12, 12, 15, 29), false, "+15555550199"));
        model.setChats(chats, now);
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.index(0, 0).data(NewChatModel::IsDirectRole).toBool(), false);
        QCOMPARE(model.index(0, 0).data(NewChatModel::ChatIdRole).toLongLong(), 10);
        QCOMPARE(model.index(0, 0).data(NewChatModel::SubtitleRole).toString(),
                 QStringLiteral("15:29"));

        // In-place update emits dataChanged without modelReset when row identity stays identical.
        QSignalSpy resetSpy(&model, &QAbstractItemModel::modelReset);
        QSignalSpy dataSpy(&model, &QAbstractItemModel::dataChanged);
        chats[1].title = "New Friend";
        model.setChats(chats, now);
        QCOMPARE(resetSpy.count(), 0);
        QCOMPARE(dataSpy.count(), 1);
        QCOMPARE(model.index(0, 0).data(NewChatModel::TitleRole).toString(),
                 QStringLiteral("New Friend"));
        QCOMPARE(model.index(0, 0).data(NewChatModel::SubtitleRole).toString(),
                 QStringLiteral("+15555550199"));

        // Coalesced in-place update across multiple rows: rows 0 & 1 change, row 2 unchanged.
        chats.push_back(makeChat(11, "iMessage;-;+15555550200", "Jordan",
                                 utcMs(2026, 12, 12, 14, 0), false, "+15555550200 Jordan"));
        model.setQuery(QString());
        model.setChats(chats, now);
        resetSpy.clear();
        dataSpy.clear();
        chats[0].title = "Alex Updated";
        chats[1].title = "Friend Updated";
        model.setChats(chats, now);
        QCOMPARE(resetSpy.count(), 0);
        QCOMPARE(dataSpy.count(), 1);
        QCOMPARE(dataSpy.at(0).at(0).toModelIndex().row(), 0);
        QCOMPARE(dataSpy.at(0).at(1).toModelIndex().row(), 1);
    }
};

TAPBACK_OFFSCREEN_TEST_MAIN(NewChatModelTest)
#include "new_chat_model_test.moc"
