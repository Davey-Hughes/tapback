#include "offscreen_main.h"
#include "search_model.h"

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
        .last_message_preview = std::nullopt,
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
        makeChat(3, "iMessage;-;+15555550199", "Lunch club", std::nullopt, false, false, false,
                 "+15555550199"),
    };
}

tapback_ffi::SearchHitView makeHit(int64_t chatId, const std::string &chatTitle, int64_t messageId,
                                   std::optional<std::string> sender, bool fromMe,
                                   const std::string &text, int64_t at) {
    return tapback_ffi::SearchHitView{
        .chat_id = chatId,
        .chat_title = chatTitle,
        .message_id = messageId,
        .sender = std::move(sender),
        .from_me = fromMe,
        .text = text,
        .at = at,
    };
}

} // namespace

class SearchModelTest : public QObject {
    Q_OBJECT

private slots:
    void emptyQueryListsAllChatsOnly() {
        SearchModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);

        QCOMPARE(model.count(), 0);
        QCOMPARE(model.chatMatchCount(), 0);
        QCOMPARE(model.messageHitCount(), 0);
        QCOMPARE(model.query(), QString());
        QVERIFY(!model.searching());
        QVERIFY(!model.unsupported());
        QCOMPARE(model.errorText(), QString());
        QVERIFY(!model.targetAt(-1).has_value());
        QVERIFY(!model.targetAt(0).has_value());
        QVERIFY(!model.data(QModelIndex(), SearchModel::RowKindRole).isValid());

        const QHash<int, QByteArray> roles = model.roleNames();
        QCOMPARE(roles.value(SearchModel::RowKindRole), QByteArrayLiteral("rowKind"));
        QCOMPARE(roles.value(SearchModel::SectionRole), QByteArrayLiteral("section"));
        QCOMPARE(roles.value(SearchModel::ChatIdRole), QByteArrayLiteral("chatId"));
        QCOMPARE(roles.value(SearchModel::ChatTitleRole), QByteArrayLiteral("chatTitle"));
        QCOMPARE(roles.value(SearchModel::MessageIdRole), QByteArrayLiteral("messageId"));
        QCOMPARE(roles.value(SearchModel::SenderRole), QByteArrayLiteral("sender"));
        QCOMPARE(roles.value(SearchModel::FromMeRole), QByteArrayLiteral("fromMe"));
        QCOMPARE(roles.value(SearchModel::SnippetRole), QByteArrayLiteral("snippet"));
        QCOMPARE(roles.value(SearchModel::TimeTextRole), QByteArrayLiteral("timeText"));
        QCOMPARE(roles.value(SearchModel::AtRole), QByteArrayLiteral("at"));
        QCOMPARE(roles.value(SearchModel::UnreadRole), QByteArrayLiteral("unread"));
        QCOMPARE(roles.value(SearchModel::IsGroupRole), QByteArrayLiteral("isGroup"));

        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        QSignalSpy countSpy(&model, &SearchModel::countChanged);
        QSignalSpy chatCountSpy(&model, &SearchModel::chatMatchCountChanged);
        QSignalSpy hitCountSpy(&model, &SearchModel::messageHitCountChanged);
        model.setChats(sampleChats(), now);

        QCOMPARE(countSpy.count(), 1);
        QCOMPARE(chatCountSpy.count(), 1);
        QCOMPARE(hitCountSpy.count(), 0);
        QCOMPARE(model.count(), 3);
        QCOMPARE(model.chatMatchCount(), 3);
        QCOMPARE(model.messageHitCount(), 0);
        QCOMPARE(model.rowCount(model.index(0, 0)), 0);
        QVERIFY(!model.data(model.index(0, 0), Qt::UserRole + 999).isValid());

        const QModelIndex r0 = model.index(0, 0);
        QCOMPARE(r0.data(SearchModel::RowKindRole).toString(), QStringLiteral("chat"));
        QCOMPARE(r0.data(SearchModel::SectionRole).toString(), QStringLiteral("Chats"));
        QCOMPARE(r0.data(SearchModel::ChatIdRole).toLongLong(), 1);
        QCOMPARE(r0.data(SearchModel::ChatTitleRole).toString(), QStringLiteral("Alex Example"));
        QCOMPARE(r0.data(Qt::DisplayRole).toString(), QStringLiteral("Alex Example"));
        QCOMPARE(r0.data(SearchModel::MessageIdRole).toLongLong(), 0);
        QCOMPARE(r0.data(SearchModel::SenderRole).toString(), QString());
        QCOMPARE(r0.data(SearchModel::FromMeRole).toBool(), false);
        QCOMPARE(r0.data(SearchModel::SnippetRole).toString(), QString());
        QCOMPARE(r0.data(SearchModel::TimeTextRole).toString(), QStringLiteral("15:00"));
        QCOMPARE(r0.data(SearchModel::AtRole).toLongLong(), 0);
        QCOMPARE(r0.data(SearchModel::UnreadRole).toBool(), true);
        QCOMPARE(r0.data(SearchModel::IsGroupRole).toBool(), false);

        const QModelIndex r1 = model.index(1, 0);
        QCOMPARE(r1.data(SearchModel::RowKindRole).toString(), QStringLiteral("chat"));
        QCOMPARE(r1.data(SearchModel::SectionRole).toString(), QStringLiteral("Chats"));
        QCOMPARE(r1.data(SearchModel::ChatIdRole).toLongLong(), 2);
        QCOMPARE(r1.data(SearchModel::TimeTextRole).toString(), QStringLiteral("Yesterday"));
        QCOMPARE(r1.data(SearchModel::UnreadRole).toBool(), false);
        QCOMPARE(r1.data(SearchModel::IsGroupRole).toBool(), true);

        const QModelIndex r2 = model.index(2, 0);
        QCOMPARE(r2.data(SearchModel::RowKindRole).toString(), QStringLiteral("chat"));
        QCOMPARE(r2.data(SearchModel::SectionRole).toString(), QStringLiteral("Chats"));
        QCOMPARE(r2.data(SearchModel::ChatIdRole).toLongLong(), 3);
        QCOMPARE(r2.data(SearchModel::TimeTextRole).toString(), QString());
    }

    void queryFiltersChatsByTitleAndSearchTerms() {
        SearchModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        model.setChats(sampleChats(), now);

        QSignalSpy querySpy(&model, &SearchModel::queryChanged);
        model.setQuery(QStringLiteral("5550101"));
        QCOMPARE(querySpy.count(), 1);
        QCOMPARE(model.query(), QStringLiteral("5550101"));
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.chatMatchCount(), 1);
        QCOMPARE(model.messageHitCount(), 0);
        QCOMPARE(model.index(0, 0).data(SearchModel::ChatIdRole).toLongLong(), 1);
        QCOMPARE(model.index(0, 0).data(SearchModel::ChatTitleRole).toString(),
                 QStringLiteral("Alex Example"));

        // Repeat query is a no-op.
        model.setQuery(QStringLiteral("5550101"));
        QCOMPARE(querySpy.count(), 1);

        // Case-insensitive match on group chat title.
        model.setQuery(QStringLiteral("  weekend  "));
        QCOMPARE(querySpy.count(), 2);
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.chatMatchCount(), 1);
        QCOMPARE(model.index(0, 0).data(SearchModel::ChatIdRole).toLongLong(), 2);
        QCOMPARE(model.index(0, 0).data(SearchModel::IsGroupRole).toBool(), true);

        // Case-insensitive match on search_terms (e.g. SAM@EXAMPLE).
        model.setQuery(QStringLiteral("SAM@EXAMPLE"));
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.index(0, 0).data(SearchModel::ChatIdRole).toLongLong(), 2);

        // Updating chats in place emits dataChanged when matching IDs/order stay identical.
        QSignalSpy resetSpy(&model, &QAbstractItemModel::modelReset);
        QSignalSpy dataSpy(&model, &QAbstractItemModel::dataChanged);
        auto updated = sampleChats();
        updated[1].unread = true;
        model.setChats(updated, now);
        QCOMPARE(resetSpy.count(), 0);
        QCOMPARE(dataSpy.count(), 1);
        QVERIFY(model.index(0, 0).data(SearchModel::UnreadRole).toBool());

        // Updating chats so a previously non-matching chat now matches refreshes visible rows.
        updated[0].search_terms += " sam@example.com";
        model.setChats(updated, now);
        QCOMPARE(resetSpy.count(), 1);
        QCOMPARE(model.count(), 2);
        QCOMPARE(model.chatMatchCount(), 2);
        QCOMPARE(model.index(0, 0).data(SearchModel::ChatIdRole).toLongLong(), 1);
        QCOMPARE(model.index(1, 0).data(SearchModel::ChatIdRole).toLongLong(), 2);

        // Coalesced in-place update across multiple rows: rows 0 & 1 change, row 2 unchanged.
        model.setQuery(QString());
        resetSpy.clear();
        dataSpy.clear();
        updated[0].unread = false;
        updated[1].unread = false;
        model.setChats(updated, now);
        QCOMPARE(resetSpy.count(), 0);
        QCOMPARE(dataSpy.count(), 1);
        QCOMPARE(dataSpy.at(0).at(0).toModelIndex().row(), 0);
        QCOMPARE(dataSpy.at(0).at(1).toModelIndex().row(), 1);
    }

    void messageHitsAppendUnderMessagesSection() {
        SearchModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        model.setChats(sampleChats(), now);

        model.setQuery(QStringLiteral("lunch"));
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.chatMatchCount(), 1);
        QCOMPARE(model.messageHitCount(), 0);

        std::vector<tapback_ffi::SearchHitView> hits = {
            makeHit(1, "Alex Example", 501, "Alex Example", false, "Lunch\nat\tnoon",
                    utcMs(2026, 12, 12, 12, 15)),
            makeHit(2, "Weekend plans", 602, std::nullopt, true, "Pick lunch spot",
                    utcMs(2026, 12, 11, 9, 30)),
        };

        QSignalSpy countSpy(&model, &SearchModel::countChanged);
        QSignalSpy chatCountSpy(&model, &SearchModel::chatMatchCountChanged);
        QSignalSpy hitCountSpy(&model, &SearchModel::messageHitCountChanged);
        model.setSearchResults(std::move(hits), false, QString(), now);

        QCOMPARE(countSpy.count(), 1);
        QCOMPARE(chatCountSpy.count(), 0);
        QCOMPARE(hitCountSpy.count(), 1);
        QCOMPARE(model.count(), 3);
        QCOMPARE(model.chatMatchCount(), 1);
        QCOMPARE(model.messageHitCount(), 2);

        // Row 0: matching chat ("Lunch club")
        const QModelIndex chatRow = model.index(0, 0);
        QCOMPARE(chatRow.data(SearchModel::RowKindRole).toString(), QStringLiteral("chat"));
        QCOMPARE(chatRow.data(SearchModel::SectionRole).toString(), QStringLiteral("Chats"));
        QCOMPARE(chatRow.data(SearchModel::ChatIdRole).toLongLong(), 3);

        // Row 1: first message hit
        const QModelIndex hit0 = model.index(1, 0);
        QCOMPARE(hit0.data(SearchModel::RowKindRole).toString(), QStringLiteral("message"));
        QCOMPARE(hit0.data(SearchModel::SectionRole).toString(), QStringLiteral("Messages"));
        QCOMPARE(hit0.data(SearchModel::ChatIdRole).toLongLong(), 1);
        QCOMPARE(hit0.data(SearchModel::ChatTitleRole).toString(), QStringLiteral("Alex Example"));
        QCOMPARE(hit0.data(SearchModel::MessageIdRole).toLongLong(), 501);
        QCOMPARE(hit0.data(SearchModel::SenderRole).toString(), QStringLiteral("Alex Example"));
        QCOMPARE(hit0.data(SearchModel::FromMeRole).toBool(), false);
        QCOMPARE(hit0.data(SearchModel::SnippetRole).toString(), QStringLiteral("Lunch at noon"));
        QCOMPARE(hit0.data(Qt::DisplayRole).toString(), QStringLiteral("Lunch at noon"));
        QCOMPARE(hit0.data(SearchModel::TimeTextRole).toString(), QStringLiteral("12:15"));
        QCOMPARE(hit0.data(SearchModel::AtRole).toLongLong(), utcMs(2026, 12, 12, 12, 15));
        QCOMPARE(hit0.data(SearchModel::UnreadRole).toBool(), false);
        QCOMPARE(hit0.data(SearchModel::IsGroupRole).toBool(), false);

        // Row 2: second message hit
        const QModelIndex hit1 = model.index(2, 0);
        QCOMPARE(hit1.data(SearchModel::RowKindRole).toString(), QStringLiteral("message"));
        QCOMPARE(hit1.data(SearchModel::SectionRole).toString(), QStringLiteral("Messages"));
        QCOMPARE(hit1.data(SearchModel::ChatIdRole).toLongLong(), 2);
        QCOMPARE(hit1.data(SearchModel::ChatTitleRole).toString(), QStringLiteral("Weekend plans"));
        QCOMPARE(hit1.data(SearchModel::MessageIdRole).toLongLong(), 602);
        QCOMPARE(hit1.data(SearchModel::SenderRole).toString(), QString());
        QCOMPARE(hit1.data(SearchModel::FromMeRole).toBool(), true);
        QCOMPARE(hit1.data(SearchModel::SnippetRole).toString(), QStringLiteral("Pick lunch spot"));
        QCOMPARE(hit1.data(SearchModel::TimeTextRole).toString(), QStringLiteral("Yesterday"));
        QCOMPARE(hit1.data(SearchModel::AtRole).toLongLong(), utcMs(2026, 12, 11, 9, 30));

        // targetAt for chat, message, and out-of-bounds.
        const auto chatTarget = model.targetAt(0);
        QVERIFY(chatTarget.has_value());
        QVERIFY(!chatTarget->isMessage);
        QCOMPARE(chatTarget->chatId, int64_t{3});
        QCOMPARE(chatTarget->messageId, int64_t{0});
        QCOMPARE(chatTarget->at, int64_t{0});

        const auto msgTarget = model.targetAt(1);
        QVERIFY(msgTarget.has_value());
        QVERIFY(msgTarget->isMessage);
        QCOMPARE(msgTarget->chatId, int64_t{1});
        QCOMPARE(msgTarget->messageId, int64_t{501});
        QCOMPARE(msgTarget->at, utcMs(2026, 12, 12, 12, 15));

        QVERIFY(!model.targetAt(-1).has_value());
        QVERIFY(!model.targetAt(model.count()).has_value());

        // Whitespace-only query omits message hits and lists all chats.
        model.setQuery(QStringLiteral("   "));
        QCOMPARE(model.count(), 3);
        QCOMPARE(model.chatMatchCount(), 3);
        QCOMPARE(model.messageHitCount(), 0);
    }

    void unsupportedErrorAndClearStates() {
        SearchModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        model.setChats(sampleChats(), now);
        model.setQuery(QStringLiteral("lunch"));

        QSignalSpy searchingSpy(&model, &SearchModel::searchingChanged);
        QSignalSpy unsupportedSpy(&model, &SearchModel::unsupportedChanged);
        QSignalSpy errorSpy(&model, &SearchModel::errorTextChanged);

        model.setSearching(true);
        QCOMPARE(searchingSpy.count(), 1);
        QVERIFY(model.searching());

        // Repeat setSearching(true) does not re-emit.
        model.setSearching(true);
        QCOMPARE(searchingSpy.count(), 1);

        model.setSearchResults({}, true, QString(), now);
        QVERIFY(!model.searching());
        QVERIFY(model.unsupported());
        QCOMPARE(model.errorText(), QString());
        QCOMPARE(searchingSpy.count(), 2);
        QCOMPARE(unsupportedSpy.count(), 1);
        QCOMPARE(errorSpy.count(), 0);

        // Repeat identical results emit no state change signals.
        model.setSearchResults({}, true, QString(), now);
        QCOMPARE(searchingSpy.count(), 2);
        QCOMPARE(unsupportedSpy.count(), 1);
        QCOMPARE(errorSpy.count(), 0);

        model.setSearchResults({}, false, QStringLiteral("search failed"), now);
        QVERIFY(!model.searching());
        QVERIFY(!model.unsupported());
        QCOMPARE(model.errorText(), QStringLiteral("search failed"));
        QCOMPARE(unsupportedSpy.count(), 2);
        QCOMPARE(errorSpy.count(), 1);

        // Populate hits + error + unsupported, then clearResults() preserves chat matches.
        model.setSearching(true);
        model.setSearchResults({makeHit(1, "Alex Example", 701, "Alex Example", false, "lunch?",
                                        utcMs(2026, 12, 12, 13, 0))},
                               true, QStringLiteral("partial error"), now);
        QCOMPARE(model.count(), 2);
        QCOMPARE(model.chatMatchCount(), 1);
        QCOMPARE(model.messageHitCount(), 1);

        model.setSearching(true);
        searchingSpy.clear();
        unsupportedSpy.clear();
        errorSpy.clear();

        model.clearResults();
        QVERIFY(!model.searching());
        QVERIFY(!model.unsupported());
        QCOMPARE(model.errorText(), QString());
        QCOMPARE(searchingSpy.count(), 1);
        QCOMPARE(unsupportedSpy.count(), 1);
        QCOMPARE(errorSpy.count(), 1);
        QCOMPARE(model.count(), 1);
        QCOMPARE(model.chatMatchCount(), 1);
        QCOMPARE(model.messageHitCount(), 0);
        QCOMPARE(model.index(0, 0).data(SearchModel::ChatIdRole).toLongLong(), 3);

        // Calling clearResults() when already clear emits nothing.
        model.clearResults();
        QCOMPARE(searchingSpy.count(), 1);
        QCOMPARE(unsupportedSpy.count(), 1);
        QCOMPARE(errorSpy.count(), 1);
    }
};

TAPBACK_OFFSCREEN_TEST_MAIN(SearchModelTest)
#include "search_model_test.moc"
