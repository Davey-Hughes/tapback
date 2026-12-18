#include "formatters.h"
#include "messages_model.h"
#include "offscreen_main.h"

#include <QAbstractItemModelTester>
#include <QDate>
#include <QDateTime>
#include <QHash>
#include <QSet>
#include <QSignalSpy>
#include <QTest>
#include <QTime>
#include <QTimeZone>
#include <QUrl>
#include <QVariantList>
#include <QVariantMap>

#include <cstdint>
#include <optional>
#include <string>
#include <vector>

namespace {

qint64 utcMs(int year, int month, int day, int hour, int minute) {
    return QDateTime(QDate(year, month, day), QTime(hour, minute), QTimeZone::utc())
        .toMSecsSinceEpoch();
}

tapback_ffi::MessageView makeRowMessage(int64_t id, bool fromMe, std::optional<std::string> sender,
                                        tapback_ffi::Body body, int64_t at) {
    return tapback_ffi::MessageView{
        .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{id}},
        .from_me = fromMe,
        .sender = std::move(sender),
        .body = std::move(body),
        .at = at,
        .edited = false,
        .reply = std::nullopt,
        .reactions = {},
        .attachments = {},
        .send_state = std::nullopt,
        .delivery = std::nullopt,
        .thread_id = std::nullopt,
        .thread_reply_count = 0,
    };
}

tapback_ffi::MessageView makeLocalMessage(uint64_t localId, std::string text, int64_t at,
                                          tapback_ffi::SendState state) {
    return tapback_ffi::MessageView{
        .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kLocal{localId}},
        .from_me = true,
        .sender = std::nullopt,
        .body = tapback_ffi::Body{tapback_ffi::Body::kText{std::move(text)}},
        .at = at,
        .edited = false,
        .reply = std::nullopt,
        .reactions = {},
        .attachments = {},
        .send_state = state,
        .delivery = std::nullopt,
        .thread_id = std::nullopt,
        .thread_reply_count = 0,
    };
}

tapback_ffi::ConversationView makeConversation(int64_t chatId, bool isGroup,
                                               std::vector<tapback_ffi::MessageView> messages) {
    return tapback_ffi::ConversationView{
        .chat_id = chatId,
        .title = isGroup ? "Weekend plans" : "Alex Example",
        .is_group = isGroup,
        .messages = std::move(messages),
        .has_older = false,
        .loading_older = false,
        .has_newer = false,
        .loading_newer = false,
        .can_send = true,
    };
}

} // namespace

class MessagesModelTest : public QObject {
    Q_OBJECT

private slots:
    void rendersDayHeadersAndGroupSenderRuns() {
        MessagesModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());

        QCOMPARE(model.count(), 0);
        QVERIFY(!model.data(QModelIndex(), MessagesModel::BodyTextRole).isValid());
        QVERIFY(!model.messageByLocalId(1).has_value());
        model.setSearchHighlight(QSet<qint64>{1}, 1);
        model.setSearchHighlight(QSet<qint64>{}, -1);

        const QHash<int, QByteArray> roles = model.roleNames();
        QCOMPARE(roles.value(MessagesModel::MessageKeyKindRole), QByteArrayLiteral("isLocal"));
        QCOMPARE(roles.value(MessagesModel::MessageIdRole), QByteArrayLiteral("messageId"));
        QCOMPARE(roles.value(MessagesModel::FromMeRole), QByteArrayLiteral("fromMe"));
        QCOMPARE(roles.value(MessagesModel::SenderRole), QByteArrayLiteral("sender"));
        QCOMPARE(roles.value(MessagesModel::ShowSenderRole), QByteArrayLiteral("showSender"));
        QCOMPARE(roles.value(MessagesModel::ShowTimeHeaderRole),
                 QByteArrayLiteral("showTimeHeader"));
        QCOMPARE(roles.value(MessagesModel::TimeHeaderTextRole),
                 QByteArrayLiteral("timeHeaderText"));
        QCOMPARE(roles.value(MessagesModel::IsGroupStartRole), QByteArrayLiteral("isGroupStart"));
        QCOMPARE(roles.value(MessagesModel::IsGroupEndRole), QByteArrayLiteral("isGroupEnd"));
        QCOMPARE(roles.value(MessagesModel::BodyTextRole), QByteArrayLiteral("bodyText"));
        QCOMPARE(roles.value(MessagesModel::IsUnsentRole), QByteArrayLiteral("isUnsent"));
        QCOMPARE(roles.value(MessagesModel::IsUnsupportedRole), QByteArrayLiteral("isUnsupported"));
        QCOMPARE(roles.value(MessagesModel::EditedRole), QByteArrayLiteral("edited"));
        QCOMPARE(roles.value(MessagesModel::HasReplyRole), QByteArrayLiteral("hasReply"));
        QCOMPARE(roles.value(MessagesModel::ReplyTextRole), QByteArrayLiteral("replyText"));
        QCOMPARE(roles.value(MessagesModel::TimeTextRole), QByteArrayLiteral("timeText"));
        QCOMPARE(roles.value(MessagesModel::ReactionsRole), QByteArrayLiteral("reactions"));
        QCOMPARE(roles.value(MessagesModel::AttachmentsRole), QByteArrayLiteral("attachments"));
        QCOMPARE(roles.value(MessagesModel::HasSendStateRole), QByteArrayLiteral("hasSendState"));
        QCOMPARE(roles.value(MessagesModel::SendStateTextRole), QByteArrayLiteral("sendStateText"));
        QCOMPARE(roles.value(MessagesModel::CanRetryRole), QByteArrayLiteral("canRetry"));
        QCOMPARE(roles.value(MessagesModel::SendFailedRole), QByteArrayLiteral("sendFailed"));
        QCOMPARE(roles.value(MessagesModel::DeliveryTextRole), QByteArrayLiteral("deliveryText"));
        QCOMPARE(roles.value(MessagesModel::DeliveryFailedRole),
                 QByteArrayLiteral("deliveryFailed"));
        QCOMPARE(roles.value(MessagesModel::IsSearchMatchRole), QByteArrayLiteral("isSearchMatch"));
        QCOMPARE(roles.value(MessagesModel::IsCurrentSearchMatchRole),
                 QByteArrayLiteral("isCurrentSearchMatch"));

        std::vector<tapback_ffi::MessageView> msgs;
        msgs.push_back(makeRowMessage(1, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"m0"}},
                                      utcMs(2026, 12, 10, 10, 0)));
        msgs.push_back(makeRowMessage(2, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"m1"}},
                                      utcMs(2026, 12, 10, 10, 1)));
        msgs.push_back(makeRowMessage(3, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"m2"}},
                                      utcMs(2026, 12, 10, 10, 20)));
        msgs.push_back(makeRowMessage(4, false, "Sam Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"m3"}},
                                      utcMs(2026, 12, 10, 10, 25)));
        msgs.push_back(makeRowMessage(5, true, std::nullopt,
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"m4"}},
                                      utcMs(2026, 12, 10, 10, 26)));
        msgs.push_back(makeRowMessage(6, false, "Sam Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"m5"}},
                                      utcMs(2026, 12, 10, 10, 27)));
        msgs.push_back(makeRowMessage(7, false, "Sam Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"m6"}},
                                      utcMs(2026, 12, 11, 9, 0)));
        msgs.push_back(makeRowMessage(8, false, std::nullopt,
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"m7"}},
                                      utcMs(2026, 12, 12, 8, 0)));

        QSignalSpy countSpy(&model, &MessagesModel::countChanged);
        model.setConversation(makeConversation(10, true, std::move(msgs)), now);
        QCOMPARE(countSpy.count(), 1);
        QCOMPARE(model.count(), 8);
        QCOMPARE(model.rowCount(model.index(0, 0)), 0);
        QVERIFY(!model.data(model.index(0, 0), Qt::UserRole + 999).isValid());

        // Row 0: first message -> time header (with date) + sender + group start
        QVERIFY(model.index(0, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(0, 0).data(MessagesModel::TimeHeaderTextRole).toString(),
                 QStringLiteral("Thu, Dec 10 · 10:00"));
        QVERIFY(model.index(0, 0).data(MessagesModel::ShowSenderRole).toBool());
        QVERIFY(model.index(0, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(!model.index(0, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QCOMPARE(model.index(0, 0).data(MessagesModel::SenderRole).toString(),
                 QStringLiteral("Alex Example"));

        // Row 1: same sender within 5 min -> collapsed, ends cluster before 19m gap
        QVERIFY(!model.index(1, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(1, 0).data(MessagesModel::TimeHeaderTextRole).toString(), QString());
        QVERIFY(!model.index(1, 0).data(MessagesModel::ShowSenderRole).toBool());
        QVERIFY(!model.index(1, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(1, 0).data(MessagesModel::IsGroupEndRole).toBool());

        // Row 2: 19-minute gap -> time header + new cluster + showSender true
        QVERIFY(model.index(2, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(2, 0).data(MessagesModel::TimeHeaderTextRole).toString(),
                 QStringLiteral("10:20"));
        QVERIFY(model.index(2, 0).data(MessagesModel::ShowSenderRole).toBool());
        QVERIFY(model.index(2, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(2, 0).data(MessagesModel::IsGroupEndRole).toBool());

        // Row 3: sender changed -> showSender true
        QVERIFY(!model.index(3, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QVERIFY(model.index(3, 0).data(MessagesModel::ShowSenderRole).toBool());
        QVERIFY(model.index(3, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(3, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QCOMPARE(model.index(3, 0).data(MessagesModel::SenderRole).toString(),
                 QStringLiteral("Sam Example"));

        // Row 4: outgoing -> showSender false
        QVERIFY(model.index(4, 0).data(MessagesModel::FromMeRole).toBool());
        QVERIFY(!model.index(4, 0).data(MessagesModel::ShowSenderRole).toBool());
        QCOMPARE(model.index(4, 0).data(MessagesModel::SenderRole).toString(), QString());

        // Row 5: incoming after outgoing -> showSender true
        QVERIFY(model.index(5, 0).data(MessagesModel::ShowSenderRole).toBool());

        // Row 6: same sender across day boundary -> showTimeHeader + showSender true
        QVERIFY(model.index(6, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(6, 0).data(MessagesModel::TimeHeaderTextRole).toString(),
                 QStringLiteral("Yesterday 09:00"));
        QVERIFY(model.index(6, 0).data(MessagesModel::ShowSenderRole).toBool());

        // Row 7: incoming without sender name -> showTimeHeader true, showSender false
        QVERIFY(model.index(7, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(7, 0).data(MessagesModel::TimeHeaderTextRole).toString(),
                 QStringLiteral("Today 08:00"));
        QVERIFY(!model.index(7, 0).data(MessagesModel::ShowSenderRole).toBool());

        // 1:1 chat never shows sender header even with sender set.
        std::vector<tapback_ffi::MessageView> oneOnOne;
        oneOnOne.push_back(makeRowMessage(11, false, "Alex Example",
                                          tapback_ffi::Body{tapback_ffi::Body::kText{"hi"}},
                                          utcMs(2026, 12, 12, 8, 0)));
        model.setConversation(makeConversation(11, false, std::move(oneOnOne)), now);
        QVERIFY(!model.index(0, 0).data(MessagesModel::ShowSenderRole).toBool());
    }

    void rendersBodiesRepliesReactionsAndAttachments() {
        MessagesModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());

        tapback_ffi::MessageView rich = makeRowMessage(
            201, false, "Alex Example", tapback_ffi::Body{tapback_ffi::Body::kText{"Hello world"}},
            utcMs(2026, 12, 12, 10, 0));
        rich.edited = true;
        rich.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Meet at\nnoon"}};
        rich.reactions = {
            tapback_ffi::ReactionCount{"love", 1, false},
            tapback_ffi::ReactionCount{"like", 3, true},
        };
        rich.attachments = {
            tapback_ffi::AttachmentView{
                tapback_ffi::AttachmentKind::kPhoto, "menu.jpg", 2048000,
                tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}}},
            tapback_ffi::AttachmentView{
                tapback_ffi::AttachmentKind::kPhoto, "pic.png", std::nullopt,
                tapback_ffi::PreviewState{tapback_ffi::PreviewState::kLoading{}}},
            tapback_ffi::AttachmentView{tapback_ffi::AttachmentKind::kPhoto, "ready.heic", 1500,
                                        tapback_ffi::PreviewState{tapback_ffi::PreviewState::kReady{
                                            "/tmp/cache/ready.jpg"}}},
            tapback_ffi::AttachmentView{
                tapback_ffi::AttachmentKind::kPhoto, "bad.heic", 500,
                tapback_ffi::PreviewState{tapback_ffi::PreviewState::kFailed{"sips failed"}}},
            tapback_ffi::AttachmentView{
                tapback_ffi::AttachmentKind::kFile, "doc.pdf", 12000,
                tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}}},
            tapback_ffi::AttachmentView{
                tapback_ffi::AttachmentKind::kMissing, "gone.mov", std::nullopt,
                tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}}},
        };

        tapback_ffi::MessageView unsent =
            makeRowMessage(202, true, std::nullopt, tapback_ffi::Body{tapback_ffi::Body::kUnsent{}},
                           utcMs(2026, 12, 12, 10, 5));
        unsent.edited = true;
        unsent.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kUnknown{}};

        tapback_ffi::MessageView unsupported = makeRowMessage(
            203, false, "Alex Example", tapback_ffi::Body{tapback_ffi::Body::kUnsupported{}},
            utcMs(2026, 12, 12, 10, 6));
        unsupported.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kUnknown{}};

        std::vector<tapback_ffi::MessageView> msgs;
        msgs.push_back(std::move(rich));
        msgs.push_back(std::move(unsent));
        msgs.push_back(std::move(unsupported));
        model.setConversation(makeConversation(1, false, std::move(msgs)), now);

        const QModelIndex r0 = model.index(0, 0);
        QCOMPARE(r0.data(MessagesModel::BodyTextRole).toString(), QStringLiteral("Hello world"));
        QVERIFY(!r0.data(MessagesModel::IsUnsentRole).toBool());
        QVERIFY(!r0.data(MessagesModel::IsUnsupportedRole).toBool());
        QVERIFY(r0.data(MessagesModel::EditedRole).toBool());
        QVERIFY(r0.data(MessagesModel::HasReplyRole).toBool());
        QCOMPARE(r0.data(MessagesModel::ReplyTextRole).toString(), QStringLiteral("Meet at noon"));
        QCOMPARE(r0.data(MessagesModel::TimeTextRole).toString(),
                 tapback::fmt::formatMessageTime(utcMs(2026, 12, 12, 10, 0)));

        const QVariantList reactions = r0.data(MessagesModel::ReactionsRole).toList();
        QCOMPARE(reactions.size(), 2);
        QCOMPARE(reactions.at(0).toMap().value(QStringLiteral("label")).toString(),
                 QStringLiteral("❤"));
        QCOMPARE(reactions.at(0).toMap().value(QStringLiteral("mine")).toBool(), false);
        QCOMPARE(reactions.at(1).toMap().value(QStringLiteral("label")).toString(),
                 QStringLiteral("👍 3"));
        QCOMPARE(reactions.at(1).toMap().value(QStringLiteral("mine")).toBool(), true);

        const QVariantList atts = r0.data(MessagesModel::AttachmentsRole).toList();
        QCOMPARE(atts.size(), 6);

        const QVariantMap a0 = atts.at(0).toMap();
        QCOMPARE(a0.value(QStringLiteral("index")).toInt(), 0);
        QCOMPARE(a0.value(QStringLiteral("kind")).toString(), QStringLiteral("photo"));
        QCOMPARE(a0.value(QStringLiteral("name")).toString(), QStringLiteral("menu.jpg"));
        QCOMPARE(a0.value(QStringLiteral("sizeText")).toString(), QStringLiteral("2.0 MB"));
        QCOMPARE(a0.value(QStringLiteral("previewState")).toString(), QStringLiteral("none"));
        QCOMPARE(a0.value(QStringLiteral("previewUrl")).toUrl(), QUrl());
        QCOMPARE(a0.value(QStringLiteral("previewError")).toString(), QString());

        const QVariantMap a1 = atts.at(1).toMap();
        QCOMPARE(a1.value(QStringLiteral("index")).toInt(), 1);
        QCOMPARE(a1.value(QStringLiteral("kind")).toString(), QStringLiteral("photo"));
        QCOMPARE(a1.value(QStringLiteral("sizeText")).toString(), QString());
        QCOMPARE(a1.value(QStringLiteral("previewState")).toString(), QStringLiteral("loading"));
        QCOMPARE(a1.value(QStringLiteral("previewUrl")).toUrl(), QUrl());

        const QVariantMap a2 = atts.at(2).toMap();
        QCOMPARE(a2.value(QStringLiteral("index")).toInt(), 2);
        QCOMPARE(a2.value(QStringLiteral("previewState")).toString(), QStringLiteral("ready"));
        QCOMPARE(a2.value(QStringLiteral("previewUrl")).toUrl(),
                 QUrl::fromLocalFile(QStringLiteral("/tmp/cache/ready.jpg")));
        QCOMPARE(a2.value(QStringLiteral("previewError")).toString(), QString());

        const QVariantMap a3 = atts.at(3).toMap();
        QCOMPARE(a3.value(QStringLiteral("index")).toInt(), 3);
        QCOMPARE(a3.value(QStringLiteral("previewState")).toString(), QStringLiteral("failed"));
        QCOMPARE(a3.value(QStringLiteral("previewUrl")).toUrl(), QUrl());
        QCOMPARE(a3.value(QStringLiteral("previewError")).toString(),
                 QStringLiteral("sips failed"));

        const QVariantMap a4 = atts.at(4).toMap();
        QCOMPARE(a4.value(QStringLiteral("index")).toInt(), 4);
        QCOMPARE(a4.value(QStringLiteral("kind")).toString(), QStringLiteral("file"));
        QCOMPARE(a4.value(QStringLiteral("sizeText")).toString(), QStringLiteral("12 KB"));

        const QVariantMap a5 = atts.at(5).toMap();
        QCOMPARE(a5.value(QStringLiteral("index")).toInt(), 5);
        QCOMPARE(a5.value(QStringLiteral("kind")).toString(), QStringLiteral("missing"));
        QCOMPARE(a5.value(QStringLiteral("name")).toString(), QStringLiteral("gone.mov"));

        // Unsent suppresses body edits and withdrawn content.
        const QModelIndex r1 = model.index(1, 0);
        QVERIFY(r1.data(MessagesModel::IsUnsentRole).toBool());
        QVERIFY(!r1.data(MessagesModel::IsUnsupportedRole).toBool());
        QCOMPARE(r1.data(MessagesModel::BodyTextRole).toString(), QStringLiteral("Message unsent"));
        QVERIFY(!r1.data(MessagesModel::EditedRole).toBool());
        QVERIFY(!r1.data(MessagesModel::HasReplyRole).toBool());
        QCOMPARE(r1.data(MessagesModel::ReplyTextRole).toString(), QString());

        // Unsupported + Unknown reply
        const QModelIndex r2 = model.index(2, 0);
        QVERIFY(r2.data(MessagesModel::IsUnsupportedRole).toBool());
        QVERIFY(!r2.data(MessagesModel::IsUnsentRole).toBool());
        QCOMPARE(r2.data(MessagesModel::BodyTextRole).toString(),
                 QStringLiteral("[message tapback can't show]"));
        QVERIFY(r2.data(MessagesModel::HasReplyRole).toBool());
        QCOMPARE(r2.data(MessagesModel::ReplyTextRole).toString(),
                 QStringLiteral("Replying to earlier message"));
    }

    void rendersSendStatesDeliveryStatusesAndSearchHighlights() {
        MessagesModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());

        std::vector<tapback_ffi::MessageView> msgs;

        auto d1 = makeRowMessage(101, true, std::nullopt,
                                 tapback_ffi::Body{tapback_ffi::Body::kText{"d1"}},
                                 utcMs(2026, 12, 12, 12, 0));
        d1.delivery =
            tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kDelivered{std::nullopt}};
        msgs.push_back(std::move(d1));

        auto d2 = makeRowMessage(102, true, std::nullopt,
                                 tapback_ffi::Body{tapback_ffi::Body::kText{"d2"}},
                                 utcMs(2026, 12, 12, 12, 1));
        d2.delivery = tapback_ffi::DeliveryStatus{
            tapback_ffi::DeliveryStatus::kRead{utcMs(2026, 12, 12, 14, 7)}};
        msgs.push_back(std::move(d2));

        auto d3 = makeRowMessage(103, true, std::nullopt,
                                 tapback_ffi::Body{tapback_ffi::Body::kText{"d3"}},
                                 utcMs(2026, 12, 12, 12, 2));
        d3.delivery = tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kSentAsSms{}};
        msgs.push_back(std::move(d3));

        auto d4 = makeRowMessage(104, true, std::nullopt,
                                 tapback_ffi::Body{tapback_ffi::Body::kText{"d4"}},
                                 utcMs(2026, 12, 12, 12, 3));
        d4.delivery = tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kFailed{}};
        msgs.push_back(std::move(d4));

        msgs.push_back(makeLocalMessage(1, "up", utcMs(2026, 12, 12, 12, 4),
                                        tapback_ffi::SendState::kUploading));
        msgs.push_back(makeLocalMessage(2, "sending", utcMs(2026, 12, 12, 12, 5),
                                        tapback_ffi::SendState::kSending));
        msgs.push_back(
            makeLocalMessage(3, "sent", utcMs(2026, 12, 12, 12, 6), tapback_ffi::SendState::kSent));
        msgs.push_back(makeLocalMessage(4, "failed", utcMs(2026, 12, 12, 12, 7),
                                        tapback_ffi::SendState::kNotSent));
        msgs.push_back(makeLocalMessage(5, "maybe", utcMs(2026, 12, 12, 12, 8),
                                        tapback_ffi::SendState::kMaybeSent));

        model.setConversation(makeConversation(1, false, std::move(msgs)), now);

        QCOMPARE(model.index(0, 0).data(MessagesModel::MessageKeyKindRole).toBool(), false);
        QCOMPARE(model.index(0, 0).data(MessagesModel::MessageIdRole).toLongLong(), 101);
        QVERIFY(!model.index(0, 0).data(MessagesModel::HasSendStateRole).toBool());
        QVERIFY(!model.index(0, 0).data(MessagesModel::CanRetryRole).toBool());
        QVERIFY(!model.index(0, 0).data(MessagesModel::SendFailedRole).toBool());
        QCOMPARE(model.index(0, 0).data(MessagesModel::DeliveryTextRole).toString(),
                 QStringLiteral("Delivered"));
        QVERIFY(!model.index(0, 0).data(MessagesModel::DeliveryFailedRole).toBool());

        QCOMPARE(model.index(1, 0).data(MessagesModel::DeliveryTextRole).toString(),
                 QStringLiteral("Read 14:07"));
        QCOMPARE(model.index(2, 0).data(MessagesModel::DeliveryTextRole).toString(),
                 QStringLiteral("Sent as SMS"));
        QCOMPARE(model.index(3, 0).data(MessagesModel::DeliveryTextRole).toString(),
                 QStringLiteral("Not delivered"));
        QVERIFY(model.index(3, 0).data(MessagesModel::DeliveryFailedRole).toBool());

        struct ExpectedLocal {
            int row;
            qint64 id;
            const char *text;
            bool canRetry;
            bool sendFailed;
        };
        const ExpectedLocal expected[] = {
            {4, 1, "Uploading…", false, false},
            {5, 2, "Sending…", false, false},
            {6, 3, "Sent", false, false},
            {7, 4, "Not sent", true, true},
            {8, 5, "May not have sent — check your phone", true, false},
        };
        for (const auto &e : expected) {
            const QModelIndex idx = model.index(e.row, 0);
            QCOMPARE(idx.data(MessagesModel::MessageKeyKindRole).toBool(), true);
            QCOMPARE(idx.data(MessagesModel::MessageIdRole).toLongLong(), e.id);
            QCOMPARE(idx.data(MessagesModel::HasSendStateRole).toBool(), true);
            QCOMPARE(idx.data(MessagesModel::SendStateTextRole).toString(),
                     QString::fromUtf8(e.text));
            QCOMPARE(idx.data(MessagesModel::CanRetryRole).toBool(), e.canRetry);
            QCOMPARE(idx.data(MessagesModel::SendFailedRole).toBool(), e.sendFailed);
            QCOMPARE(idx.data(MessagesModel::DeliveryTextRole).toString(), QString());
            QCOMPARE(idx.data(MessagesModel::DeliveryFailedRole).toBool(), false);
        }

        const auto foundLocal = model.messageByLocalId(4);
        QVERIFY(foundLocal.has_value());
        QVERIFY(std::holds_alternative<tapback_ffi::Body::kText>(foundLocal->body.get_variant()));
        QCOMPARE(std::get<tapback_ffi::Body::kText>(foundLocal->body.get_variant()).v1,
                 std::string("failed"));
        QVERIFY(!model.messageByLocalId(999).has_value());

        // Search highlights ignore local rows even if local_id collides with a matchId.
        QSignalSpy dataSpy(&model, &QAbstractItemModel::dataChanged);
        model.setSearchHighlight(QSet<qint64>{4, 101, 102}, 102);
        QVERIFY(dataSpy.count() >= 1);
        QVERIFY(model.index(0, 0).data(MessagesModel::IsSearchMatchRole).toBool());
        QVERIFY(!model.index(0, 0).data(MessagesModel::IsCurrentSearchMatchRole).toBool());
        QVERIFY(model.index(1, 0).data(MessagesModel::IsSearchMatchRole).toBool());
        QVERIFY(model.index(1, 0).data(MessagesModel::IsCurrentSearchMatchRole).toBool());
        QVERIFY(!model.index(2, 0).data(MessagesModel::IsSearchMatchRole).toBool());
        QVERIFY(!model.index(7, 0).data(MessagesModel::IsSearchMatchRole).toBool());

        // Clearing highlight clears affected rows.
        model.setSearchHighlight(QSet<qint64>{}, -1);
        QVERIFY(!model.index(0, 0).data(MessagesModel::IsSearchMatchRole).toBool());
        QVERIFY(!model.index(1, 0).data(MessagesModel::IsCurrentSearchMatchRole).toBool());
    }

    void prependPreservesRowsAndUpdatesDayHeaders() {
        MessagesModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());

        std::vector<tapback_ffi::MessageView> initial;
        initial.push_back(makeRowMessage(103, false, "Alex Example",
                                         tapback_ffi::Body{tapback_ffi::Body::kText{"m103"}},
                                         utcMs(2026, 12, 12, 10, 0)));
        initial.push_back(makeRowMessage(104, false, "Sam Example",
                                         tapback_ffi::Body{tapback_ffi::Body::kText{"m104"}},
                                         utcMs(2026, 12, 12, 10, 5)));
        model.setConversation(makeConversation(5, true, std::move(initial)), now);

        QVERIFY(model.index(0, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(0, 0).data(MessagesModel::TimeHeaderTextRole).toString(),
                 QStringLiteral("Today 10:00"));
        QVERIFY(model.index(0, 0).data(MessagesModel::ShowSenderRole).toBool());

        QSignalSpy rowsInsertedSpy(&model, &QAbstractItemModel::rowsInserted);
        QSignalSpy modelResetSpy(&model, &QAbstractItemModel::modelReset);
        QSignalSpy dataChangedSpy(&model, &QAbstractItemModel::dataChanged);
        QSignalSpy prependedSpy(&model, &MessagesModel::prependedRows);
        QSignalSpy countSpy(&model, &MessagesModel::countChanged);

        // Prepend two older messages: 101 (Yesterday, Alex) and 102 (Today 09:57, Alex).
        // Boundary row 103 (now index 2) merges into both Today and Alex's 5-min cluster.
        std::vector<tapback_ffi::MessageView> withOlder;
        withOlder.push_back(makeRowMessage(101, false, "Alex Example",
                                           tapback_ffi::Body{tapback_ffi::Body::kText{"m101"}},
                                           utcMs(2026, 12, 11, 23, 0)));
        withOlder.push_back(makeRowMessage(102, false, "Alex Example",
                                           tapback_ffi::Body{tapback_ffi::Body::kText{"m102"}},
                                           utcMs(2026, 12, 12, 9, 57)));
        withOlder.push_back(makeRowMessage(103, false, "Alex Example",
                                           tapback_ffi::Body{tapback_ffi::Body::kText{"m103"}},
                                           utcMs(2026, 12, 12, 10, 0)));
        withOlder.push_back(makeRowMessage(104, false, "Sam Example",
                                           tapback_ffi::Body{tapback_ffi::Body::kText{"m104"}},
                                           utcMs(2026, 12, 12, 10, 5)));
        model.setConversation(makeConversation(5, true, std::move(withOlder)), now);

        QCOMPARE(modelResetSpy.count(), 0);
        QCOMPARE(rowsInsertedSpy.count(), 1);
        QCOMPARE(rowsInsertedSpy.at(0).at(1).toInt(), 0);
        QCOMPARE(rowsInsertedSpy.at(0).at(2).toInt(), 1);
        QCOMPARE(prependedSpy.count(), 1);
        QCOMPARE(prependedSpy.at(0).at(0).toInt(), 2);
        QCOMPARE(countSpy.count(), 1);
        QCOMPARE(model.count(), 4);

        QVERIFY(model.index(0, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(0, 0).data(MessagesModel::TimeHeaderTextRole).toString(),
                 QStringLiteral("Yesterday 23:00"));
        QVERIFY(model.index(0, 0).data(MessagesModel::ShowSenderRole).toBool());
        QVERIFY(model.index(0, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(0, 0).data(MessagesModel::IsGroupEndRole).toBool());

        QVERIFY(model.index(1, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(1, 0).data(MessagesModel::TimeHeaderTextRole).toString(),
                 QStringLiteral("Today 09:57"));
        QVERIFY(model.index(1, 0).data(MessagesModel::ShowSenderRole).toBool());
        QVERIFY(model.index(1, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(!model.index(1, 0).data(MessagesModel::IsGroupEndRole).toBool());

        QVERIFY(!model.index(2, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(2, 0).data(MessagesModel::TimeHeaderTextRole).toString(), QString());
        QVERIFY(!model.index(2, 0).data(MessagesModel::ShowSenderRole).toBool());
        QVERIFY(!model.index(2, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(2, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QCOMPARE(model.index(2, 0).data(MessagesModel::MessageIdRole).toLongLong(), 103);

        QVERIFY(dataChangedSpy.count() >= 1);
        bool sawBoundaryRowUpdate = false;
        for (const auto &call : dataChangedSpy) {
            if (call.at(0).toModelIndex().row() <= 2 && call.at(1).toModelIndex().row() >= 2) {
                sawBoundaryRowUpdate = true;
            }
        }
        QVERIFY(sawBoundaryRowUpdate);
    }

    void appendsTailAndUpdatesInPlaceWithoutReset() {
        MessagesModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());

        auto m1 = makeRowMessage(101, true, std::nullopt,
                                 tapback_ffi::Body{tapback_ffi::Body::kText{"photo"}},
                                 utcMs(2026, 12, 12, 10, 0));
        m1.attachments.push_back(tapback_ffi::AttachmentView{
            tapback_ffi::AttachmentKind::kPhoto, "pic.jpg", 1024,
            tapback_ffi::PreviewState{tapback_ffi::PreviewState::kLoading{}}});
        m1.delivery =
            tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kDelivered{std::nullopt}};

        std::vector<tapback_ffi::MessageView> base;
        base.push_back(m1);
        model.setConversation(makeConversation(5, false, base), now);

        QSignalSpy rowsInsertedSpy(&model, &QAbstractItemModel::rowsInserted);
        QSignalSpy modelResetSpy(&model, &QAbstractItemModel::modelReset);
        QSignalSpy dataChangedSpy(&model, &QAbstractItemModel::dataChanged);
        QSignalSpy prependedSpy(&model, &MessagesModel::prependedRows);

        // In-place preview + delivery update emits dataChanged without reset or insert.
        base[0].attachments[0].preview =
            tapback_ffi::PreviewState{tapback_ffi::PreviewState::kReady{"/tmp/pic.jpg"}};
        base[0].delivery = tapback_ffi::DeliveryStatus{
            tapback_ffi::DeliveryStatus::kRead{utcMs(2026, 12, 12, 14, 0)}};
        model.setConversation(makeConversation(5, false, base), now);

        QCOMPARE(modelResetSpy.count(), 0);
        QCOMPARE(rowsInsertedSpy.count(), 0);
        QCOMPARE(prependedSpy.count(), 0);
        QCOMPARE(dataChangedSpy.count(), 1);
        QCOMPARE(model.index(0, 0).data(MessagesModel::DeliveryTextRole).toString(),
                 QStringLiteral("Read 14:00"));
        QCOMPARE(model.index(0, 0)
                     .data(MessagesModel::AttachmentsRole)
                     .toList()
                     .at(0)
                     .toMap()
                     .value(QStringLiteral("previewState"))
                     .toString(),
                 QStringLiteral("ready"));

        // Tail append updates existing delivery receipt and inserts new tail row without reset.
        base[0].delivery = std::nullopt;
        base.push_back(makeLocalMessage(7, "next", utcMs(2026, 12, 12, 14, 5),
                                        tapback_ffi::SendState::kSending));
        model.setConversation(makeConversation(5, false, base), now);

        QCOMPARE(modelResetSpy.count(), 0);
        QCOMPARE(prependedSpy.count(), 0);
        QCOMPARE(rowsInsertedSpy.count(), 1);
        QCOMPARE(rowsInsertedSpy.at(0).at(1).toInt(), 1);
        QCOMPARE(rowsInsertedSpy.at(0).at(2).toInt(), 1);
        QCOMPARE(model.count(), 2);
        QCOMPARE(model.index(0, 0).data(MessagesModel::DeliveryTextRole).toString(), QString());
        QCOMPARE(model.index(1, 0).data(MessagesModel::MessageIdRole).toLongLong(), 7);

        // Diverged history on same chat (same size and larger size) resets model.
        std::vector<tapback_ffi::MessageView> jumped;
        jumped.push_back(makeRowMessage(900, false, std::nullopt,
                                        tapback_ffi::Body{tapback_ffi::Body::kText{"latest"}},
                                        utcMs(2026, 12, 12, 15, 0)));
        model.setConversation(makeConversation(5, false, jumped), now);
        QCOMPARE(modelResetSpy.count(), 1);
        QCOMPARE(model.count(), 1);

        std::vector<tapback_ffi::MessageView> jumpedMore;
        jumpedMore.push_back(makeRowMessage(910, false, std::nullopt,
                                            tapback_ffi::Body{tapback_ffi::Body::kText{"other1"}},
                                            utcMs(2026, 12, 12, 15, 1)));
        jumpedMore.push_back(makeRowMessage(911, false, std::nullopt,
                                            tapback_ffi::Body{tapback_ffi::Body::kText{"other2"}},
                                            utcMs(2026, 12, 12, 15, 2)));
        model.setConversation(makeConversation(5, false, jumpedMore), now);
        QCOMPARE(modelResetSpy.count(), 2);
        QCOMPARE(model.count(), 2);

        // Switching chat_id resets model.
        model.setConversation(makeConversation(6, false, jumped), now);
        QCOMPARE(modelResetSpy.count(), 3);

        // Same chat previously empty inserts without emitting prependedRows.
        model.setConversation(makeConversation(7, false, {}), now);
        QCOMPARE(modelResetSpy.count(), 4);
        QCOMPARE(model.count(), 0);
        model.setConversation(makeConversation(7, false, jumped), now);
        QCOMPARE(modelResetSpy.count(), 4);
        QCOMPARE(rowsInsertedSpy.count(), 2);
        QCOMPARE(prependedSpy.count(), 0);
        QCOMPARE(model.count(), 1);

        // Clearing conversation resets to empty; repeated nullopt is a no-op.
        model.setConversation(std::nullopt, now);
        QCOMPARE(modelResetSpy.count(), 5);
        QCOMPARE(model.count(), 0);
        model.setConversation(std::nullopt, now);
        QCOMPARE(modelResetSpy.count(), 5);
    }

    void rendersAndUpdatesDirectConversation() {
        MessagesModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());

        QSignalSpy rowsInsertedSpy(&model, &QAbstractItemModel::rowsInserted);
        QSignalSpy modelResetSpy(&model, &QAbstractItemModel::modelReset);
        QSignalSpy dataChangedSpy(&model, &QAbstractItemModel::dataChanged);
        QSignalSpy prependedSpy(&model, &MessagesModel::prependedRows);

        tapback_ffi::DirectConversationView direct{
            .to = "+15555550101",
            .messages = {},
            .can_send = true,
        };
        model.setDirectConversation(direct, now);
        QCOMPARE(modelResetSpy.count(), 1);
        QCOMPARE(model.count(), 0);

        // Empty -> 1 local message inserts without reset or prependedRows; isGroup is false.
        auto first = makeLocalMessage(1, "hello", utcMs(2026, 12, 12, 15, 0),
                                      tapback_ffi::SendState::kSending);
        first.sender = "Alex Example";
        direct.messages.push_back(first);
        model.setDirectConversation(direct, now);
        QCOMPARE(modelResetSpy.count(), 1);
        QCOMPARE(prependedSpy.count(), 0);
        QCOMPARE(rowsInsertedSpy.count(), 1);
        QCOMPARE(model.count(), 1);
        QVERIFY(!model.index(0, 0).data(MessagesModel::ShowSenderRole).toBool());

        // Append second local message and update first to NotSent incrementally.
        direct.messages[0].send_state = tapback_ffi::SendState::kNotSent;
        direct.messages.push_back(makeLocalMessage(2, "second", utcMs(2026, 12, 12, 15, 1),
                                                   tapback_ffi::SendState::kSending));
        model.setDirectConversation(direct, now);
        QCOMPARE(modelResetSpy.count(), 1);
        QCOMPARE(rowsInsertedSpy.count(), 2);
        QCOMPARE(dataChangedSpy.count(), 1);
        QVERIFY(model.index(0, 0).data(MessagesModel::CanRetryRole).toBool());
        QVERIFY(model.index(0, 0).data(MessagesModel::SendFailedRole).toBool());

        // Switching direct recipient resets model.
        tapback_ffi::DirectConversationView other{
            .to = "sam@example.com",
            .messages = {makeLocalMessage(3, "hi", utcMs(2026, 12, 12, 15, 2),
                                          tapback_ffi::SendState::kSent)},
            .can_send = true,
        };
        model.setDirectConversation(other, now);
        QCOMPARE(modelResetSpy.count(), 2);
        QCOMPARE(model.count(), 1);

        // Clearing direct conversation resets cleanly.
        model.setDirectConversation(std::nullopt, now);
        QCOMPARE(modelResetSpy.count(), 3);
        QCOMPARE(model.count(), 0);
    }

    void settlesLocalToRowWithoutReset() {
        MessagesModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 13), QTime(15, 30), QTimeZone::utc());

        auto r101 = makeRowMessage(101, false, "Alex Example",
                                   tapback_ffi::Body{tapback_ffi::Body::kText{"m101"}},
                                   utcMs(2026, 12, 12, 10, 0));
        auto r102 = makeRowMessage(102, true, std::nullopt,
                                   tapback_ffi::Body{tapback_ffi::Body::kText{"m102"}},
                                   utcMs(2026, 12, 12, 10, 5));
        r102.delivery =
            tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kDelivered{std::nullopt}};
        auto local1 = makeLocalMessage(1, "sending", utcMs(2026, 12, 12, 10, 6),
                                       tapback_ffi::SendState::kSending);

        model.setConversation(makeConversation(12, true, {r101, r102, local1}), now);
        QCOMPARE(model.count(), 3);
        QCOMPARE(model.index(1, 0).data(MessagesModel::DeliveryTextRole).toString(),
                 QStringLiteral("Delivered"));
        QVERIFY(model.index(2, 0).data(MessagesModel::MessageKeyKindRole).toBool());

        // 1. Same-count settlement: Local(1) -> Row(900) removes/inserts only row 2, updates
        //    Row(102)'s cleared delivery receipt via dataChanged, and updates day header.
        {
            QSignalSpy modelResetSpy(&model, &QAbstractItemModel::modelReset);
            QSignalSpy rowsRemovedSpy(&model, &QAbstractItemModel::rowsRemoved);
            QSignalSpy rowsInsertedSpy(&model, &QAbstractItemModel::rowsInserted);
            QSignalSpy dataChangedSpy(&model, &QAbstractItemModel::dataChanged);
            QSignalSpy prependedSpy(&model, &MessagesModel::prependedRows);
            QSignalSpy countSpy(&model, &MessagesModel::countChanged);

            auto r102Updated = r102;
            r102Updated.delivery = std::nullopt;
            auto r900 = makeRowMessage(900, true, std::nullopt,
                                       tapback_ffi::Body{tapback_ffi::Body::kText{"sending"}},
                                       utcMs(2026, 12, 13, 8, 0));
            r900.delivery =
                tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kDelivered{std::nullopt}};

            model.setConversation(makeConversation(12, true, {r101, r102Updated, r900}), now);

            QCOMPARE(modelResetSpy.count(), 0);
            QCOMPARE(prependedSpy.count(), 0);
            QCOMPARE(countSpy.count(), 0);
            QCOMPARE(model.count(), 3);

            QCOMPARE(rowsRemovedSpy.count(), 1);
            QCOMPARE(rowsRemovedSpy.at(0).at(1).toInt(), 2);
            QCOMPARE(rowsRemovedSpy.at(0).at(2).toInt(), 2);

            QCOMPARE(rowsInsertedSpy.count(), 1);
            QCOMPARE(rowsInsertedSpy.at(0).at(1).toInt(), 2);
            QCOMPARE(rowsInsertedSpy.at(0).at(2).toInt(), 2);

            QCOMPARE(dataChangedSpy.count(), 1);
            QCOMPARE(dataChangedSpy.at(0).at(0).toModelIndex().row(), 1);
            QCOMPARE(dataChangedSpy.at(0).at(1).toModelIndex().row(), 1);

            QCOMPARE(model.index(1, 0).data(MessagesModel::DeliveryTextRole).toString(), QString());
            QCOMPARE(model.index(2, 0).data(MessagesModel::MessageKeyKindRole).toBool(), false);
            QCOMPARE(model.index(2, 0).data(MessagesModel::MessageIdRole).toLongLong(), 900);
            QCOMPARE(model.index(2, 0).data(MessagesModel::DeliveryTextRole).toString(),
                     QStringLiteral("Delivered"));
            QVERIFY(model.index(2, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
            QCOMPARE(model.index(2, 0).data(MessagesModel::TimeHeaderTextRole).toString(),
                     QStringLiteral("Today 08:00"));
            QVERIFY(!model.index(2, 0).data(MessagesModel::ShowSenderRole).toBool());
        }

        // 2. Append Local(2) followed by concurrent incoming Row(902) before Local(2) settles
        //    to Row(903) after Row(902): tests replacement + concurrent insert + boundary
        //    showSender and deliveryText updates without resetting.
        auto r102Cleared = r102;
        r102Cleared.delivery = std::nullopt;
        auto r900 = makeRowMessage(900, true, std::nullopt,
                                   tapback_ffi::Body{tapback_ffi::Body::kText{"sending"}},
                                   utcMs(2026, 12, 13, 8, 0));
        r900.delivery =
            tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kDelivered{std::nullopt}};
        auto local2 = makeLocalMessage(2, "second", utcMs(2026, 12, 13, 8, 5),
                                       tapback_ffi::SendState::kSending);
        model.setConversation(makeConversation(12, true, {r101, r102Cleared, r900, local2}), now);
        QCOMPARE(model.count(), 4);

        {
            QSignalSpy modelResetSpy(&model, &QAbstractItemModel::modelReset);
            QSignalSpy rowsRemovedSpy(&model, &QAbstractItemModel::rowsRemoved);
            QSignalSpy rowsInsertedSpy(&model, &QAbstractItemModel::rowsInserted);
            QSignalSpy dataChangedSpy(&model, &QAbstractItemModel::dataChanged);
            QSignalSpy prependedSpy(&model, &MessagesModel::prependedRows);
            QSignalSpy countSpy(&model, &MessagesModel::countChanged);

            auto r900Cleared = r900;
            r900Cleared.delivery = std::nullopt;
            auto r901 = makeRowMessage(901, true, std::nullopt,
                                       tapback_ffi::Body{tapback_ffi::Body::kText{"second"}},
                                       utcMs(2026, 12, 13, 8, 5));
            r901.delivery = tapback_ffi::DeliveryStatus{
                tapback_ffi::DeliveryStatus::kRead{utcMs(2026, 12, 13, 8, 6)}};
            auto r902 = makeRowMessage(902, false, "Alex Example",
                                       tapback_ffi::Body{tapback_ffi::Body::kText{"reply"}},
                                       utcMs(2026, 12, 13, 8, 7));

            model.setConversation(
                makeConversation(12, true, {r101, r102Cleared, r900Cleared, r901, r902}), now);

            QCOMPARE(modelResetSpy.count(), 0);
            QCOMPARE(prependedSpy.count(), 0);
            QCOMPARE(countSpy.count(), 1);
            QCOMPARE(model.count(), 5);

            QCOMPARE(rowsRemovedSpy.count(), 1);
            QCOMPARE(rowsRemovedSpy.at(0).at(1).toInt(), 3);
            QCOMPARE(rowsRemovedSpy.at(0).at(2).toInt(), 3);

            QCOMPARE(rowsInsertedSpy.count(), 1);
            QCOMPARE(rowsInsertedSpy.at(0).at(1).toInt(), 3);
            QCOMPARE(rowsInsertedSpy.at(0).at(2).toInt(), 4);

            QCOMPARE(dataChangedSpy.count(), 1);
            QCOMPARE(dataChangedSpy.at(0).at(0).toModelIndex().row(), 2);
            QCOMPARE(dataChangedSpy.at(0).at(1).toModelIndex().row(), 2);

            QCOMPARE(model.index(2, 0).data(MessagesModel::DeliveryTextRole).toString(), QString());
            QCOMPARE(model.index(3, 0).data(MessagesModel::MessageKeyKindRole).toBool(), false);
            QCOMPARE(model.index(3, 0).data(MessagesModel::MessageIdRole).toLongLong(), 901);
            QCOMPARE(model.index(3, 0).data(MessagesModel::DeliveryTextRole).toString(),
                     QStringLiteral("Read 08:06"));
            QVERIFY(!model.index(3, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
            QVERIFY(!model.index(3, 0).data(MessagesModel::ShowSenderRole).toBool());

            QCOMPARE(model.index(4, 0).data(MessagesModel::MessageIdRole).toLongLong(), 902);
            QVERIFY(!model.index(4, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
            QVERIFY(model.index(4, 0).data(MessagesModel::ShowSenderRole).toBool());
            QCOMPARE(model.index(4, 0).data(MessagesModel::SenderRole).toString(),
                     QStringLiteral("Alex Example"));
        }

        // 3. Reordered non-tail Local(3) -> Row(904) settles after incoming Row(903) from the
        //    same sender as Row(902), flipping Row(903)'s showSender from true to false.
        auto r900Cleared = r900;
        r900Cleared.delivery = std::nullopt;
        auto r901 = makeRowMessage(901, true, std::nullopt,
                                   tapback_ffi::Body{tapback_ffi::Body::kText{"second"}},
                                   utcMs(2026, 12, 13, 8, 5));
        auto r902 = makeRowMessage(902, false, "Alex Example",
                                   tapback_ffi::Body{tapback_ffi::Body::kText{"reply"}},
                                   utcMs(2026, 12, 13, 8, 7));
        auto local3 = makeLocalMessage(3, "third", utcMs(2026, 12, 13, 8, 8),
                                       tapback_ffi::SendState::kSending);
        auto r903 = makeRowMessage(903, false, "Alex Example",
                                   tapback_ffi::Body{tapback_ffi::Body::kText{"follow-up"}},
                                   utcMs(2026, 12, 13, 8, 9));
        model.setConversation(
            makeConversation(12, true, {r101, r102Cleared, r900Cleared, r901, r902, local3, r903}),
            now);
        QCOMPARE(model.count(), 7);
        QVERIFY(model.index(6, 0).data(MessagesModel::ShowSenderRole).toBool());

        {
            QSignalSpy modelResetSpy(&model, &QAbstractItemModel::modelReset);
            QSignalSpy rowsRemovedSpy(&model, &QAbstractItemModel::rowsRemoved);
            QSignalSpy rowsInsertedSpy(&model, &QAbstractItemModel::rowsInserted);

            auto r904 = makeRowMessage(904, true, std::nullopt,
                                       tapback_ffi::Body{tapback_ffi::Body::kText{"third"}},
                                       utcMs(2026, 12, 13, 8, 10));
            model.setConversation(
                makeConversation(12, true,
                                 {r101, r102Cleared, r900Cleared, r901, r902, r903, r904}),
                now);

            QCOMPARE(modelResetSpy.count(), 0);
            QCOMPARE(rowsRemovedSpy.count(), 1);
            QCOMPARE(rowsRemovedSpy.at(0).at(1).toInt(), 5);
            QCOMPARE(rowsRemovedSpy.at(0).at(2).toInt(), 6);
            QCOMPARE(rowsInsertedSpy.count(), 1);
            QCOMPARE(rowsInsertedSpy.at(0).at(1).toInt(), 5);
            QCOMPARE(rowsInsertedSpy.at(0).at(2).toInt(), 6);
            QCOMPARE(model.index(5, 0).data(MessagesModel::MessageIdRole).toLongLong(), 903);
            QVERIFY(!model.index(5, 0).data(MessagesModel::ShowSenderRole).toBool());
            QCOMPARE(model.index(6, 0).data(MessagesModel::MessageIdRole).toLongLong(), 904);
        }
    }

    void matchingMessageIdsAndRowLookup() {
        MessagesModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());

        QCOMPARE(model.matchingMessageIds(QStringLiteral("menu")), (std::vector<qint64>{}));
        QCOMPARE(model.rowForMessageId(101), -1);
        QVERIFY(!model.closestRowIdTo(utcMs(2026, 12, 12, 10, 0)).has_value());

        // Local-only model has no row IDs for lookup or closestRowIdTo.
        model.setDirectConversation(
            tapback_ffi::DirectConversationView{
                .to = "+15555550101",
                .messages = {makeLocalMessage(1, "menu", utcMs(2026, 12, 12, 10, 0),
                                              tapback_ffi::SendState::kSending)},
                .can_send = true,
            },
            now);
        QCOMPARE(model.matchingMessageIds(QStringLiteral("menu")), (std::vector<qint64>{}));
        QCOMPARE(model.rowForMessageId(1), -1);
        QVERIFY(!model.closestRowIdTo(utcMs(2026, 12, 12, 10, 0)).has_value());

        std::vector<tapback_ffi::MessageView> msgs;

        // 101: matches body text case-insensitively.
        msgs.push_back(makeRowMessage(101, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"Check the MENU"}},
                                      utcMs(2026, 12, 12, 10, 0)));

        // 102: incoming group sender name matches "menu".
        msgs.push_back(makeRowMessage(102, false, "Menu Bot",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"Ready"}},
                                      utcMs(2026, 12, 12, 10, 10)));

        // 103: outgoing group message with matching sender is NOT matched on sender.
        msgs.push_back(makeRowMessage(103, true, "Menu Bot",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"On it"}},
                                      utcMs(2026, 12, 12, 10, 20)));

        // 104: reply quote matches "menu".
        auto m104 = makeRowMessage(104, false, "Sam Example",
                                   tapback_ffi::Body{tapback_ffi::Body::kText{"Sounds good"}},
                                   utcMs(2026, 12, 12, 10, 30));
        m104.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"lunch menu?"}};
        msgs.push_back(std::move(m104));

        // 105: attachment filename matches "menu", with Unknown reply.
        auto m105 = makeRowMessage(105, true, std::nullopt,
                                   tapback_ffi::Body{tapback_ffi::Body::kText{"See attached"}},
                                   utcMs(2026, 12, 12, 10, 40));
        m105.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kUnknown{}};
        m105.attachments.push_back(tapback_ffi::AttachmentView{
            tapback_ffi::AttachmentKind::kFile, "Dinner_Menu.pdf", 4096,
            tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}}});
        msgs.push_back(std::move(m105));

        // 106: Unsent is ignored even when sender/reply/attachment contain "menu".
        auto m106 =
            makeRowMessage(106, false, "Menu Bot", tapback_ffi::Body{tapback_ffi::Body::kUnsent{}},
                           utcMs(2026, 12, 12, 10, 50));
        m106.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"menu"}};
        m106.attachments.push_back(tapback_ffi::AttachmentView{
            tapback_ffi::AttachmentKind::kFile, "menu.pdf", 1024,
            tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}}});
        msgs.push_back(std::move(m106));

        // 107: Unsupported is ignored even when sender/reply/attachment contain "menu".
        auto m107 = makeRowMessage(107, false, "Menu Bot",
                                   tapback_ffi::Body{tapback_ffi::Body::kUnsupported{}},
                                   utcMs(2026, 12, 12, 11, 0));
        m107.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"menu"}};
        msgs.push_back(std::move(m107));

        // Local(108): local row is ignored even though body matches "menu".
        msgs.push_back(makeLocalMessage(108, "menu draft", utcMs(2026, 12, 12, 11, 2),
                                        tapback_ffi::SendState::kSending));

        model.setConversation(makeConversation(50, true, msgs), now);

        QCOMPARE(model.matchingMessageIds(QString()), (std::vector<qint64>{}));
        QCOMPARE(model.matchingMessageIds(QStringLiteral("   ")), (std::vector<qint64>{}));
        QCOMPARE(model.matchingMessageIds(QStringLiteral("  menu  ")),
                 (std::vector<qint64>{101, 102, 104, 105}));

        // In 1:1 chat, incoming sender does not match.
        model.setConversation(makeConversation(51, false, msgs), now);
        QCOMPARE(model.matchingMessageIds(QStringLiteral("menu")),
                 (std::vector<qint64>{101, 104, 105}));

        // rowForMessageId returns display index for kRow and ignores kLocal IDs.
        QCOMPARE(model.rowForMessageId(101), 0);
        QCOMPARE(model.rowForMessageId(104), 3);
        QCOMPARE(model.rowForMessageId(107), 6);
        QCOMPARE(model.rowForMessageId(108), -1);
        QCOMPARE(model.rowForMessageId(999), -1);

        // closestRowIdTo picks nearest kRow by absolute timestamp distance, ignoring kLocal.
        QCOMPARE(model.closestRowIdTo(utcMs(2026, 12, 12, 9, 0)), std::optional<qint64>{101});
        QCOMPARE(model.closestRowIdTo(utcMs(2026, 12, 12, 10, 26)), std::optional<qint64>{104});
        QCOMPARE(model.closestRowIdTo(utcMs(2026, 12, 12, 10, 30)), std::optional<qint64>{104});
        // Exact tie between 101 (10:00) and 102 (10:10) prefers earlier row 101.
        QCOMPARE(model.closestRowIdTo(utcMs(2026, 12, 12, 10, 5)), std::optional<qint64>{101});
        // 11:02 is closer to Local(108) at 11:02, so it must pick Row(107) at 11:00.
        QCOMPARE(model.closestRowIdTo(utcMs(2026, 12, 12, 11, 2)), std::optional<qint64>{107});
    }

    void clustersMessagesBreaksOnTimeGapsAndUpdatesAppendedTail() {
        MessagesModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        const qint64 t0 = utcMs(2026, 12, 11, 23, 58);

        std::vector<tapback_ffi::MessageView> msgs;
        // 0..2: consecutive same-sender within 5 minutes (2m and exact 300,000 ms inclusive) on
        // Dec 11.
        const qint64 tC1 = utcMs(2026, 12, 11, 23, 2);
        const qint64 tC2 = tC1 + 300000;
        const qint64 tC3 = tC2 + 300001;
        const qint64 tC4 = tC3 + 899999;
        const qint64 tC5 = tC4 + 900000;
        msgs.push_back(makeRowMessage(1, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"c0"}},
                                      utcMs(2026, 12, 11, 23, 0)));
        msgs.push_back(makeRowMessage(2, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"c1"}}, tC1));
        msgs.push_back(makeRowMessage(3, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"c2"}}, tC2));
        // 3: gap = 5 min + 1 ms (300,001 ms) -> splits cluster without a time header.
        msgs.push_back(makeRowMessage(4, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"c3"}}, tC3));
        // 4: gap = 15 min - 1 ms (899,999 ms) -> still splits cluster without a time header.
        msgs.push_back(makeRowMessage(5, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"c4"}}, tC4));
        // 5: gap == 15 min (900,000 ms) on same day -> time header without date, forces cluster.
        msgs.push_back(makeRowMessage(6, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"c5"}}, tC5));
        // 6: baseline near midnight (23:58).
        msgs.push_back(makeRowMessage(7, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"c6"}}, t0));
        // 7: day change only 3 min later (Dec 12 00:01) -> time header with date + cluster split.
        msgs.push_back(makeRowMessage(8, false, "Alex Example",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"c7"}},
                                      t0 + 3 * 60 * 1000));
        // 8..9: two outgoing messages within 5 min -> clustered, showSender always false.
        msgs.push_back(makeRowMessage(9, true, std::nullopt,
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"out1"}},
                                      utcMs(2026, 12, 12, 0, 3)));
        msgs.push_back(makeRowMessage(10, true, "Me",
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"out2"}},
                                      utcMs(2026, 12, 12, 0, 5)));

        model.setConversation(makeConversation(20, true, msgs), now);
        QCOMPARE(model.count(), 10);

        // Cluster (true, false), (false, false), (false, true); showSender true only on start.
        QVERIFY(model.index(0, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(0, 0).data(MessagesModel::TimeHeaderTextRole).toString(),
                 tapback::fmt::formatTimeHeader(utcMs(2026, 12, 11, 23, 0), true, now));
        QVERIFY(model.index(0, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(!model.index(0, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(model.index(0, 0).data(MessagesModel::ShowSenderRole).toBool());

        QVERIFY(!model.index(1, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QVERIFY(!model.index(1, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(!model.index(1, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(!model.index(1, 0).data(MessagesModel::ShowSenderRole).toBool());

        QVERIFY(!model.index(2, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QVERIFY(!model.index(2, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(2, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(!model.index(2, 0).data(MessagesModel::ShowSenderRole).toBool());

        // 300,001 ms gap: new cluster, no time header, showSender true.
        QVERIFY(!model.index(3, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(3, 0).data(MessagesModel::TimeHeaderTextRole).toString(), QString());
        QVERIFY(model.index(3, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(3, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(model.index(3, 0).data(MessagesModel::ShowSenderRole).toBool());

        // 899,999 ms gap (< 15m): still no time header, starts new cluster.
        QVERIFY(!model.index(4, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QVERIFY(model.index(4, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(4, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(model.index(4, 0).data(MessagesModel::ShowSenderRole).toBool());

        // Exact 15-minute gap (900,000 ms): time header without date, forces new cluster.
        QVERIFY(model.index(5, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(5, 0).data(MessagesModel::TimeHeaderTextRole).toString(),
                 tapback::fmt::formatTimeHeader(tC5, false, now));
        QVERIFY(model.index(5, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(5, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(model.index(5, 0).data(MessagesModel::ShowSenderRole).toBool());

        // Day change across midnight within 3 minutes forces time header with date & split.
        QVERIFY(model.index(6, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(model.index(7, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
        QCOMPARE(model.index(7, 0).data(MessagesModel::TimeHeaderTextRole).toString(),
                 tapback::fmt::formatTimeHeader(t0 + 3 * 60 * 1000, true, now));
        QVERIFY(model.index(7, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(7, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(model.index(7, 0).data(MessagesModel::ShowSenderRole).toBool());

        // Outgoing pair clustered regardless of sender string; showSender false.
        QVERIFY(model.index(8, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(!model.index(8, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(!model.index(8, 0).data(MessagesModel::ShowSenderRole).toBool());
        QVERIFY(!model.index(9, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(9, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(!model.index(9, 0).data(MessagesModel::ShowSenderRole).toBool());

        // Appending a message within 5 minutes updates previous tail's isGroupEnd true -> false via
        // dataChanged without resetting the model.
        QSignalSpy modelResetSpy(&model, &QAbstractItemModel::modelReset);
        QSignalSpy rowsInsertedSpy(&model, &QAbstractItemModel::rowsInserted);
        QSignalSpy dataChangedSpy(&model, &QAbstractItemModel::dataChanged);

        msgs.push_back(makeRowMessage(11, true, std::nullopt,
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"out3"}},
                                      utcMs(2026, 12, 12, 0, 7)));
        model.setConversation(makeConversation(20, true, msgs), now);

        QCOMPARE(modelResetSpy.count(), 0);
        QCOMPARE(rowsInsertedSpy.count(), 1);
        QCOMPARE(rowsInsertedSpy.at(0).at(1).toInt(), 10);
        QCOMPARE(rowsInsertedSpy.at(0).at(2).toInt(), 10);
        QVERIFY(dataChangedSpy.count() >= 1);
        bool updatedTail = false;
        for (const auto &call : dataChangedSpy) {
            if (call.at(0).toModelIndex().row() <= 9 && call.at(1).toModelIndex().row() >= 9) {
                updatedTail = true;
            }
        }
        QVERIFY(updatedTail);
        QVERIFY(!model.index(9, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(!model.index(10, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(10, 0).data(MessagesModel::IsGroupEndRole).toBool());

        // Appending after > 5 min (6 min) keeps previous tail isGroupEnd = true.
        msgs.push_back(makeRowMessage(12, true, std::nullopt,
                                      tapback_ffi::Body{tapback_ffi::Body::kText{"out4"}},
                                      utcMs(2026, 12, 12, 0, 13)));
        model.setConversation(makeConversation(20, true, msgs), now);
        QCOMPARE(modelResetSpy.count(), 0);
        QVERIFY(model.index(10, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(model.index(11, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(!model.index(11, 0).data(MessagesModel::ShowTimeHeaderRole).toBool());
    }

    void threadClusteringDeduplicatesQuotesAndSetsFooters() {
        MessagesModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());

        const QHash<int, QByteArray> roles = model.roleNames();
        QCOMPARE(roles.value(MessagesModel::ThreadIdRole), QByteArrayLiteral("threadId"));
        QCOMPARE(roles.value(MessagesModel::ThreadReplyCountRole),
                 QByteArrayLiteral("threadReplyCount"));
        QCOMPARE(roles.value(MessagesModel::IsThreadRootRole), QByteArrayLiteral("isThreadRoot"));
        QCOMPARE(roles.value(MessagesModel::ShowReplyQuoteRole),
                 QByteArrayLiteral("showReplyQuote"));
        QCOMPARE(roles.value(MessagesModel::ShowThreadFooterRole),
                 QByteArrayLiteral("showThreadFooter"));
        QCOMPARE(roles.value(MessagesModel::ThreadFooterTextRole),
                 QByteArrayLiteral("threadFooterText"));

        const qint64 t0 = utcMs(2026, 12, 12, 10, 0);
        auto m0 = makeRowMessage(1, false, "Alex Example",
                                 tapback_ffi::Body{tapback_ffi::Body::kText{"Root"}}, t0);
        m0.thread_id = "M0";
        m0.thread_reply_count = 2;

        auto m1 =
            makeRowMessage(2, false, "Alex Example",
                           tapback_ffi::Body{tapback_ffi::Body::kText{"Normal"}}, t0 + 10 * 1000);

        auto m2 =
            makeRowMessage(3, false, "Alex Example",
                           tapback_ffi::Body{tapback_ffi::Body::kText{"Reply 1"}}, t0 + 20 * 1000);
        m2.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Root"}};
        m2.thread_id = "M0";
        m2.thread_reply_count = 2;

        auto m3 =
            makeRowMessage(4, false, "Alex Example",
                           tapback_ffi::Body{tapback_ffi::Body::kText{"Reply 2"}}, t0 + 30 * 1000);
        m3.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Root needle"}};
        m3.thread_id = "M0";
        m3.thread_reply_count = 2;

        auto m4 = makeRowMessage(5, false, "Alex Example",
                                 tapback_ffi::Body{tapback_ffi::Body::kText{"Other reply"}},
                                 t0 + 40 * 1000);
        m4.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Other root"}};
        m4.thread_id = "M9";
        m4.thread_reply_count = 1;

        model.setConversation(makeConversation(1, true, {m0, m1, m2, m3, m4}), now);
        QCOMPARE(model.count(), 5);

        const QModelIndex r0 = model.index(0, 0);
        QCOMPARE(r0.data(MessagesModel::ThreadIdRole).toString(), QStringLiteral("M0"));
        QCOMPARE(r0.data(MessagesModel::ThreadReplyCountRole).toInt(), 2);
        QVERIFY(r0.data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(r0.data(MessagesModel::IsThreadRootRole).toBool());
        QVERIFY(!r0.data(MessagesModel::ShowReplyQuoteRole).toBool());
        QVERIFY(r0.data(MessagesModel::ShowThreadFooterRole).toBool());
        QCOMPARE(r0.data(MessagesModel::ThreadFooterTextRole).toString(),
                 QStringLiteral("2 replies"));

        const QModelIndex r1 = model.index(1, 0);
        QCOMPARE(r1.data(MessagesModel::ThreadIdRole).toString(), QString());
        QCOMPARE(r1.data(MessagesModel::ThreadReplyCountRole).toInt(), 0);
        QVERIFY(r1.data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(!r1.data(MessagesModel::IsThreadRootRole).toBool());
        QVERIFY(!r1.data(MessagesModel::ShowThreadFooterRole).toBool());

        const QModelIndex r2 = model.index(2, 0);
        QVERIFY(r2.data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(!r2.data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(r2.data(MessagesModel::ShowReplyQuoteRole).toBool());
        QVERIFY(!r2.data(MessagesModel::ShowThreadFooterRole).toBool());

        const QModelIndex r3 = model.index(3, 0);
        QVERIFY(!r3.data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(r3.data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(!r3.data(MessagesModel::ShowReplyQuoteRole).toBool());
        QVERIFY(r3.data(MessagesModel::ShowThreadFooterRole).toBool());
        QCOMPARE(r3.data(MessagesModel::ThreadFooterTextRole).toString(),
                 QStringLiteral("2 replies"));

        const QModelIndex r4 = model.index(4, 0);
        QVERIFY(r4.data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(r4.data(MessagesModel::ShowReplyQuoteRole).toBool());
        QVERIFY(r4.data(MessagesModel::ShowThreadFooterRole).toBool());
        QCOMPARE(r4.data(MessagesModel::ThreadFooterTextRole).toString(),
                 QStringLiteral("1 reply"));

        // Search matching still matches M3's reply quote text even though showReplyQuote is false.
        const std::vector<qint64> matches = model.matchingMessageIds(QStringLiteral("needle"));
        QCOMPARE(matches, std::vector<qint64>{4});

        // Single reply directly beneath its parent: parent shows footer, reply does not.
        auto singleRoot =
            makeRowMessage(10, false, "Alex Example",
                           tapback_ffi::Body{tapback_ffi::Body::kText{"Single root"}}, t0);
        singleRoot.thread_id = "M10";
        singleRoot.thread_reply_count = 1;
        auto singleReply = makeRowMessage(
            11, false, "Alex Example", tapback_ffi::Body{tapback_ffi::Body::kText{"Single reply"}},
            t0 + 10 * 1000);
        singleReply.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Single root"}};
        singleReply.thread_id = "M10";
        singleReply.thread_reply_count = 1;
        model.setConversation(makeConversation(2, true, {singleRoot, singleReply}), now);
        QVERIFY(model.index(0, 0).data(MessagesModel::ShowThreadFooterRole).toBool());
        QCOMPARE(model.index(0, 0).data(MessagesModel::ThreadFooterTextRole).toString(),
                 QStringLiteral("1 reply"));
        QVERIFY(!model.index(1, 0).data(MessagesModel::ShowThreadFooterRole).toBool());
        QVERIFY(model.index(1, 0).data(MessagesModel::ShowReplyQuoteRole).toBool());

        // Consecutive replies with empty thread_id must not cluster together.
        auto emptyTid1 = makeRowMessage(20, false, "Alex Example",
                                        tapback_ffi::Body{tapback_ffi::Body::kText{"Empty 1"}}, t0);
        emptyTid1.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kUnknown{}};
        auto emptyTid2 =
            makeRowMessage(21, false, "Alex Example",
                           tapback_ffi::Body{tapback_ffi::Body::kText{"Empty 2"}}, t0 + 10 * 1000);
        emptyTid2.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kUnknown{}};
        model.setConversation(makeConversation(3, true, {emptyTid1, emptyTid2}), now);
        QVERIFY(model.index(0, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(model.index(1, 0).data(MessagesModel::IsGroupStartRole).toBool());
    }

    void threadModeSuppressesQuotesFootersAndParentReplyClustering() {
        MessagesModel model(nullptr, true);
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        const qint64 t0 = utcMs(2026, 12, 12, 10, 0);

        auto parent = makeRowMessage(1, false, "Alex Example",
                                     tapback_ffi::Body{tapback_ffi::Body::kText{"Parent"}}, t0);
        parent.thread_id = "M1";
        parent.thread_reply_count = 2;

        auto reply1 =
            makeRowMessage(2, false, "Alex Example",
                           tapback_ffi::Body{tapback_ffi::Body::kText{"Reply 1"}}, t0 + 10 * 1000);
        reply1.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Parent"}};
        reply1.thread_id = "M1";
        reply1.thread_reply_count = 2;

        auto reply2 =
            makeRowMessage(3, false, "Alex Example",
                           tapback_ffi::Body{tapback_ffi::Body::kText{"Reply 2"}}, t0 + 20 * 1000);
        reply2.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Parent"}};
        reply2.thread_id = "M1";
        reply2.thread_reply_count = 2;

        model.setThreadMessages({parent, reply1, reply2}, true, true, now);
        QCOMPARE(model.count(), 3);
        QCOMPARE(model.rawMessages().size(), size_t{3});

        for (int row = 0; row < 3; ++row) {
            const QModelIndex idx = model.index(row, 0);
            QVERIFY(!idx.data(MessagesModel::ShowReplyQuoteRole).toBool());
            QVERIFY(!idx.data(MessagesModel::ShowThreadFooterRole).toBool());
            QCOMPARE(idx.data(MessagesModel::ThreadFooterTextRole).toString(), QString());
        }

        QVERIFY(model.index(0, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(model.index(1, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(!model.index(1, 0).data(MessagesModel::IsGroupEndRole).toBool());
        QVERIFY(!model.index(2, 0).data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(model.index(2, 0).data(MessagesModel::IsGroupEndRole).toBool());
    }

    void unsentThreadParentKeepsRootFooterAndSplitsCluster() {
        MessagesModel model;
        QAbstractItemModelTester tester(&model,
                                        QAbstractItemModelTester::FailureReportingMode::QtTest);
        const QDateTime now(QDate(2026, 12, 12), QTime(15, 30), QTimeZone::utc());
        const qint64 t0 = utcMs(2026, 12, 12, 10, 0);

        auto unsentParent = makeRowMessage(1, false, "Alex Example",
                                           tapback_ffi::Body{tapback_ffi::Body::kUnsent{}}, t0);
        unsentParent.thread_id = "M0";
        unsentParent.thread_reply_count = 1;

        auto nonReply = makeRowMessage(2, false, "Alex Example",
                                       tapback_ffi::Body{tapback_ffi::Body::kText{"Follow-up"}},
                                       t0 + 60 * 1000);

        auto reply =
            makeRowMessage(3, false, "Alex Example",
                           tapback_ffi::Body{tapback_ffi::Body::kText{"Reply"}}, t0 + 120 * 1000);
        reply.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kUnknown{}};
        reply.thread_id = "M0";
        reply.thread_reply_count = 1;

        auto unsentReply =
            makeRowMessage(4, false, "Alex Example",
                           tapback_ffi::Body{tapback_ffi::Body::kUnsent{}}, t0 + 180 * 1000);
        unsentReply.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Origin"}};
        unsentReply.thread_id = "M0";
        unsentReply.thread_reply_count = 1;

        model.setConversation(
            makeConversation(1, true, {unsentParent, nonReply, reply, unsentReply}), now);
        QCOMPARE(model.count(), 4);

        const QModelIndex r0 = model.index(0, 0);
        QVERIFY(r0.data(MessagesModel::IsUnsentRole).toBool());
        QCOMPARE(r0.data(MessagesModel::BodyTextRole).toString(), QStringLiteral("Message unsent"));
        QVERIFY(r0.data(MessagesModel::IsThreadRootRole).toBool());
        QVERIFY(r0.data(MessagesModel::ShowThreadFooterRole).toBool());
        QCOMPARE(r0.data(MessagesModel::ThreadFooterTextRole).toString(),
                 QStringLiteral("1 reply"));
        QVERIFY(r0.data(MessagesModel::IsGroupEndRole).toBool());

        const QModelIndex r1 = model.index(1, 0);
        QVERIFY(r1.data(MessagesModel::IsGroupStartRole).toBool());
        QVERIFY(!r1.data(MessagesModel::IsThreadRootRole).toBool());
        QVERIFY(!r1.data(MessagesModel::ShowThreadFooterRole).toBool());

        const QModelIndex r3 = model.index(3, 0);
        QVERIFY(r3.data(MessagesModel::IsUnsentRole).toBool());
        QVERIFY(!r3.data(MessagesModel::HasReplyRole).toBool());
        QVERIFY(!r3.data(MessagesModel::IsThreadRootRole).toBool());
        QVERIFY(!r3.data(MessagesModel::ShowThreadFooterRole).toBool());
    }
};

TAPBACK_OFFSCREEN_TEST_MAIN(MessagesModelTest)
#include "messages_model_test.moc"
