#include "ffi_session_port.h"
#include "offscreen_main.h"
#include "session_bridge.h"
#include "session_port.h"
#include "window_settings.h"

#include <QCoreApplication>
#include <QDate>
#include <QDateTime>
#include <QSettings>
#include <QSignalSpy>
#include <QTemporaryDir>
#include <QTest>
#include <QTime>
#include <QTimeZone>

#include <algorithm>
#include <condition_variable>
#include <cstdint>
#include <deque>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <utility>
#include <variant>
#include <vector>

namespace {

QDateTime fixedClock() { return QDateTime(QDate(2026, 12, 12), QTime(15, 0, 0), QTimeZone::utc()); }

qint64 utcMs(int year, int month, int day, int hour, int minute) {
    return QDateTime(QDate(year, month, day), QTime(hour, minute), QTimeZone::utc())
        .toMSecsSinceEpoch();
}

tapback_ffi::ChatView makeChat(int64_t id, const std::string &title, bool unread, bool isGroup,
                               bool knownContact, std::optional<int64_t> lastMessageAt = 1000) {
    return tapback_ffi::ChatView{
        .id = id,
        .guid = "iMessage;-;chat" + std::to_string(id),
        .title = title,
        .last_message_at = lastMessageAt,
        .unread = unread,
        .is_group = isGroup,
        .known_contact = knownContact,
        .search_terms = title,
    };
}

tapback_ffi::MessageView makeMessage(tapback_ffi::MessageKey key, bool fromMe,
                                     const std::string &text,
                                     std::optional<tapback_ffi::SendState> sendState = std::nullopt,
                                     std::vector<tapback_ffi::AttachmentView> attachments = {}) {
    return tapback_ffi::MessageView{
        .key = key,
        .from_me = fromMe,
        .sender = std::nullopt,
        .body = tapback_ffi::Body{tapback_ffi::Body::kText{text}},
        .at = utcMs(2026, 12, 12, 14, 50),
        .edited = false,
        .reply = std::nullopt,
        .reactions = {},
        .attachments = std::move(attachments),
        .send_state = sendState,
        .delivery = std::nullopt,
    };
}

tapback_ffi::ConversationView makeConversation(int64_t chatId, const std::string &title,
                                               bool isGroup,
                                               std::vector<tapback_ffi::MessageView> messages,
                                               bool hasOlder = false, bool hasNewer = false,
                                               bool canSend = true) {
    return tapback_ffi::ConversationView{
        .chat_id = chatId,
        .title = title,
        .is_group = isGroup,
        .messages = std::move(messages),
        .has_older = hasOlder,
        .loading_older = false,
        .has_newer = hasNewer,
        .loading_newer = false,
        .can_send = canSend,
    };
}

class FakeSessionPort final : public SessionPort {
public:
    void pushEvent(tapback_ffi::Event event) {
        {
            std::lock_guard lock(mutex_);
            if (closed_) {
                return;
            }
            events_.push_back(std::move(event));
        }
        cv_.notify_all();
    }

    void pushEndSentinel() {
        {
            std::lock_guard lock(mutex_);
            events_.push_back(std::nullopt);
        }
        cv_.notify_all();
    }

    void send(tapback_ffi::Action action) override {
        {
            std::lock_guard lock(mutex_);
            sent_.push_back(std::move(action));
        }
        cv_.notify_all();
    }

    std::optional<tapback_ffi::Event> nextEvent() override {
        std::unique_lock lock(mutex_);
        cv_.wait(lock, [this] { return !events_.empty() || closed_; });
        if (!events_.empty()) {
            auto item = std::move(events_.front());
            events_.pop_front();
            return item;
        }
        return std::nullopt;
    }

    void close() override {
        {
            std::lock_guard lock(mutex_);
            closed_ = true;
            ++closeCount_;
        }
        cv_.notify_all();
    }

    bool isClosed() const {
        std::lock_guard lock(mutex_);
        return closed_;
    }

    int closeCount() const {
        std::lock_guard lock(mutex_);
        return closeCount_;
    }

    template <typename T> int countActions() const {
        std::lock_guard lock(mutex_);
        int count = 0;
        for (const auto &action : sent_) {
            if (std::holds_alternative<T>(action.get_variant())) {
                ++count;
            }
        }
        return count;
    }

    template <typename T, typename Fn> std::vector<T> collectActions(Fn &&extract) const {
        std::lock_guard lock(mutex_);
        std::vector<T> out;
        for (const auto &action : sent_) {
            if (auto item = extract(action)) {
                out.push_back(std::move(*item));
            }
        }
        return out;
    }

    void clearSent() {
        std::lock_guard lock(mutex_);
        sent_.clear();
    }

private:
    mutable std::mutex mutex_;
    std::condition_variable cv_;
    std::deque<std::optional<tapback_ffi::Event>> events_;
    std::vector<tapback_ffi::Action> sent_;
    bool closed_ = false;
    int closeCount_ = 0;
};

std::vector<std::vector<int64_t>> prefetchPayloads(const FakeSessionPort &port) {
    return port.collectActions<std::vector<int64_t>>(
        [](const tapback_ffi::Action &action) -> std::optional<std::vector<int64_t>> {
            if (const auto *p =
                    std::get_if<tapback_ffi::Action::kPrefetchChats>(&action.get_variant())) {
                return p->chat_ids;
            }
            return std::nullopt;
        });
}

std::vector<std::string> sendTextPayloads(const FakeSessionPort &port) {
    return port.collectActions<std::string>(
        [](const tapback_ffi::Action &action) -> std::optional<std::string> {
            if (const auto *s =
                    std::get_if<tapback_ffi::Action::kSendText>(&action.get_variant())) {
                return s->text;
            }
            return std::nullopt;
        });
}

std::vector<int64_t> seenPayloads(const FakeSessionPort &port) {
    return port.collectActions<int64_t>(
        [](const tapback_ffi::Action &action) -> std::optional<int64_t> {
            if (const auto *s = std::get_if<tapback_ffi::Action::kSeen>(&action.get_variant())) {
                return s->chat_id;
            }
            return std::nullopt;
        });
}

std::vector<int64_t> openChatPayloads(const FakeSessionPort &port) {
    return port.collectActions<int64_t>(
        [](const tapback_ffi::Action &action) -> std::optional<int64_t> {
            if (const auto *o =
                    std::get_if<tapback_ffi::Action::kOpenChat>(&action.get_variant())) {
                return o->chat_id;
            }
            return std::nullopt;
        });
}

} // namespace

class SessionBridgeTest : public QObject {
    Q_OBJECT

private slots:
    void connectsListsChatsAndPrefetchesTopChats() {
        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        auto store = std::make_unique<QSettings>(dir.filePath(QStringLiteral("tapback-qt.conf")),
                                                 QSettings::IniFormat);
        store->setValue(QStringLiteral("ui/knownContactsOnly"), false);
        WindowSettings settings(std::move(store), QStringLiteral("offscreen"));

        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(std::move(port), false, &settings, fixedClock);

        QVERIFY(bridge.chats() != nullptr);
        QVERIFY(bridge.messages() != nullptr);
        QVERIFY(!bridge.linkConnected());
        QVERIFY(!bridge.canReconnect());
        QCOMPARE(bridge.statusText(), QStringLiteral("Connecting…"));
        QVERIFY(!bridge.contactsLoading());
        QCOMPARE(bridge.fatalError(), QString());
        QVERIFY(!bridge.readOnly());
        QVERIFY(!bridge.hasActiveChat());
        QCOMPARE(bridge.activeChatId(), qint64(0));
        QVERIFY(!bridge.isDirect());
        QVERIFY(!bridge.canSend());
        QVERIFY(!bridge.knownContactsOnly());
        QVERIFY(!bridge.windowActive());
        QVERIFY(!bridge.atBottom());

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kContactsLoading{true}});
        QTRY_VERIFY(bridge.contactsLoading());

        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kLink{tapback_ffi::LinkState{tapback_ffi::LinkState::kReconnecting{
                .attempt = 1,
                .retry_in = 4000,
            }}}});
        QTRY_VERIFY(bridge.canReconnect());
        QVERIFY(!bridge.linkConnected());
        QCOMPARE(bridge.statusText(), QStringLiteral("Reconnecting at 15:00:04"));

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kContactsLoading{false}});
        QTRY_VERIFY(bridge.linkConnected());
        QVERIFY(!bridge.canReconnect());
        QCOMPARE(bridge.statusText(), QStringLiteral("Connected"));
        QTRY_VERIFY(!bridge.contactsLoading());

        std::vector<tapback_ffi::ChatView> twelveChats;
        for (int64_t i = 1; i <= 12; ++i) {
            twelveChats.push_back(
                makeChat(i, "Chat " + std::to_string(i), i == 1, false, (i % 2) == 1, 1000 + i));
        }
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{twelveChats}});
        QTRY_COMPARE(bridge.chats()->count(), 12);
        QTRY_COMPARE(prefetchPayloads(*rawPort).size(), size_t(1));
        QCOMPARE(prefetchPayloads(*rawPort)[0],
                 (std::vector<int64_t>{1, 2, 3, 4, 5, 6, 7, 8, 9, 10}));

        // Identical list (or same IDs) must not spam PrefetchChats again.
        twelveChats[0].unread = false;
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{twelveChats}});
        QTest::qWait(20);
        QCOMPARE(prefetchPayloads(*rawPort).size(), size_t(1));

        // Bidirectional sync with WindowSettings updates ChatsModel and visible prefetch list.
        QSignalSpy knownSpy(&bridge, &SessionBridge::knownContactsOnlyChanged);
        bridge.setKnownContactsOnly(true);
        QCOMPARE(knownSpy.count(), 1);
        QVERIFY(bridge.knownContactsOnly());
        QVERIFY(bridge.chats()->knownContactsOnly());
        QVERIFY(settings.knownContactsOnly());
        QCOMPARE(bridge.chats()->count(), 6);
        QCOMPARE(prefetchPayloads(*rawPort).size(), size_t(2));
        QCOMPARE(prefetchPayloads(*rawPort)[1], (std::vector<int64_t>{1, 3, 5, 7, 9, 11}));

        settings.setKnownContactsOnly(false);
        QCOMPARE(knownSpy.count(), 2);
        QVERIFY(!bridge.knownContactsOnly());
        QVERIFY(!bridge.chats()->knownContactsOnly());
        QCOMPARE(bridge.chats()->count(), 12);
    }

    void openChatSendTextAndPerChatDrafts() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        QTRY_VERIFY(bridge.linkConnected());

        bridge.openChat(1);
        QCOMPARE(openChatPayloads(*rawPort), (std::vector<int64_t>{1}));

        // Setting draft with no active chat is a safe no-op; clearing draft removes it cleanly.
        bridge.setDraftText(QStringLiteral("ignored"));
        QCOMPARE(bridge.draftText(), QString());

        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_VERIFY(bridge.hasActiveChat());
        QCOMPARE(bridge.activeChatId(), qint64(1));
        QCOMPARE(bridge.activeTitle(), QStringLiteral("Alex Example"));
        QVERIFY(!bridge.activeIsGroup());
        QVERIFY(!bridge.hasOlder());
        QVERIFY(!bridge.loadingOlder());
        QVERIFY(!bridge.hasNewer());
        QVERIFY(!bridge.loadingNewer());
        QVERIFY(bridge.canSend());

        bridge.setDraftText(QStringLiteral("  draft for chat one  "));
        QCOMPARE(bridge.draftText(), QStringLiteral("  draft for chat one  "));
        bridge.setDraftText(QString());
        QCOMPARE(bridge.draftText(), QString());
        bridge.setDraftText(QStringLiteral("  draft for chat one  "));

        bridge.openChat(2);
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(2, "Weekend plans", true, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(2));
        QCOMPARE(bridge.activeTitle(), QStringLiteral("Weekend plans"));
        QVERIFY(bridge.activeIsGroup());
        QCOMPARE(bridge.draftText(), QString());

        // Blank whitespace draft sends nothing.
        bridge.setDraftText(QStringLiteral("   \n\t "));
        bridge.sendCurrentDraft();
        QVERIFY(sendTextPayloads(*rawPort).empty());

        // Non-blank draft sends verbatim (trims-check only) and clears draft.
        bridge.setDraftText(QStringLiteral("  hi group  "));
        bridge.sendCurrentDraft();
        QCOMPARE(sendTextPayloads(*rawPort), (std::vector<std::string>{"  hi group  "}));
        QCOMPARE(bridge.draftText(), QString());

        // Switching back to chat 1 restores its preserved draft.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(1));
        QCOMPARE(bridge.draftText(), QStringLiteral("  draft for chat one  "));

        // Disconnecting clears canSend and refuses send without losing draft.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kLink{tapback_ffi::LinkState{tapback_ffi::LinkState::kFailed{
                tapback_ffi::FailReason{tapback_ffi::FailReason::kSshNotFound{}}}}}});
        QTRY_VERIFY(!bridge.linkConnected());
        QVERIFY(!bridge.canSend());
        bridge.sendCurrentDraft();
        QCOMPARE(sendTextPayloads(*rawPort).size(), size_t(1));
        QCOMPARE(bridge.draftText(), QStringLiteral("  draft for chat one  "));

        // Read-only session refuses send even when connected.
        auto roPort = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawRoPort = roPort.get();
        SessionBridge roBridge(std::move(roPort), true, nullptr, fixedClock);
        QVERIFY(roBridge.readOnly());
        rawRoPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawRoPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_VERIFY(roBridge.hasActiveChat());
        QVERIFY(!roBridge.canSend());
        roBridge.setDraftText(QStringLiteral("blocked"));
        roBridge.sendCurrentDraft();
        QVERIFY(sendTextPayloads(*rawRoPort).empty());
    }

    void retryAppendsToNonEmptyDraftWithoutSending() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);

        std::vector<tapback_ffi::MessageView> msgs;
        msgs.push_back(makeMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kLocal{42}},
                                   true, "failed first", tapback_ffi::SendState::kNotSent));
        msgs.push_back(makeMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kLocal{43}},
                                   true, "maybe sent", tapback_ffi::SendState::kMaybeSent));
        msgs.push_back(makeMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kLocal{44}},
                                   true, "already sent", tapback_ffi::SendState::kSent));
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kLocal{45}},
            .from_me = true,
            .sender = std::nullopt,
            .body = tapback_ffi::Body{tapback_ffi::Body::kUnsent{}},
            .at = utcMs(2026, 12, 12, 14, 55),
            .edited = false,
            .reply = std::nullopt,
            .reactions = {},
            .attachments = {},
            .send_state = tapback_ffi::SendState::kNotSent,
            .delivery = std::nullopt,
        });

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(1, "Alex Example", false, std::move(msgs))}});
        QTRY_VERIFY(bridge.hasActiveChat());

        QSignalSpy focusSpy(&bridge, &SessionBridge::focusComposeRequested);

        // Retrying on empty draft replaces draft and focuses compose without sending.
        bridge.retryFailedMessage(42);
        QCOMPARE(bridge.draftText(), QStringLiteral("failed first"));
        QCOMPARE(focusSpy.count(), 1);
        QVERIFY(sendTextPayloads(*rawPort).empty());

        // Retrying on non-empty draft appends on a new line without wiping existing text.
        bridge.retryFailedMessage(43);
        QCOMPARE(bridge.draftText(), QStringLiteral("failed first\nmaybe sent"));
        QCOMPARE(focusSpy.count(), 2);
        QVERIFY(sendTextPayloads(*rawPort).empty());

        // Non-retryable state (Sent), non-text body (Unsent), or missing localId are ignored.
        bridge.retryFailedMessage(44);
        bridge.retryFailedMessage(45);
        bridge.retryFailedMessage(999);
        QCOMPARE(bridge.draftText(), QStringLiteral("failed first\nmaybe sent"));
        QCOMPARE(focusSpy.count(), 2);
        QVERIFY(sendTextPayloads(*rawPort).empty());
    }

    void seenOnlyEmittedWhenActiveLiveAndAtBottom() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{
            makeChat(1, "Alex Example", true, false, true, 1000),
            makeChat(2, "Weekend plans", false, true, true, 900),
        }}});
        QTRY_COMPARE(bridge.chats()->count(), 2);

        // Historical anchor (has_newer = true) must suppress Seen even when active and atBottom.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(1, "Alex Example", false, {}, true, true, true)}});
        QTRY_VERIFY(bridge.hasActiveChat());
        QVERIFY(bridge.hasNewer());

        bridge.setWindowActive(true);
        bridge.setAtBottom(true);
        QTest::qWait(20);
        QVERIFY(seenPayloads(*rawPort).empty());

        // Once live tail arrives (has_newer = false), Seen fires once.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(1, "Alex Example", false, {}, true, false, true)}});
        QTRY_COMPARE(seenPayloads(*rawPort), (std::vector<int64_t>{1}));

        // Toggling focus/scroll without new unread state does not re-emit Seen.
        bridge.setWindowActive(false);
        bridge.setWindowActive(true);
        bridge.setAtBottom(false);
        bridge.setAtBottom(true);
        QTest::qWait(20);
        QCOMPARE(seenPayloads(*rawPort).size(), size_t(1));

        // When chat is marked read then receives a new unread message, Seen fires again.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{
            makeChat(1, "Alex Example", false, false, true, 1000),
            makeChat(2, "Weekend plans", false, true, true, 900),
        }}});
        QTest::qWait(20);
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{
            makeChat(1, "Alex Example", true, false, true, 2000),
            makeChat(2, "Weekend plans", false, true, true, 900),
        }}});
        QTRY_COMPARE(seenPayloads(*rawPort), (std::vector<int64_t>{1, 1}));

        // Opening an already-read chat never emits Seen.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(2, "Weekend plans", true, {}, false, false, true)}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(2));
        QTest::qWait(20);
        QCOMPARE(seenPayloads(*rawPort).size(), size_t(2));

        // Unread chat opened while inactive/scrolled-up waits until both windowActive and atBottom.
        rawPort->clearSent();
        bridge.setWindowActive(false);
        bridge.setAtBottom(false);
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{
            makeChat(1, "Alex Example", true, false, true, 3000),
            makeChat(2, "Weekend plans", false, true, true, 900),
        }}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(1, "Alex Example", false, {}, false, false, true)}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(1));
        QTest::qWait(20);
        QVERIFY(seenPayloads(*rawPort).empty());

        bridge.setWindowActive(true);
        QTest::qWait(20);
        QVERIFY(seenPayloads(*rawPort).empty());

        bridge.setAtBottom(true);
        QTRY_COMPARE(seenPayloads(*rawPort), (std::vector<int64_t>{1}));
    }

    void directTransitionCarriesDraftAndPaginationActions() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "+15555550199",
                .messages = {},
                .can_send = true,
            }}});
        QTRY_VERIFY(bridge.isDirect());
        QVERIFY(!bridge.hasActiveChat());
        QCOMPARE(bridge.directTo(), QStringLiteral("+15555550199"));
        QCOMPARE(bridge.activeTitle(), QStringLiteral("+15555550199"));
        QVERIFY(bridge.canSend());

        bridge.setDraftText(QStringLiteral("follow-up"));

        // Stale Conversation(None) arriving during direct compose does not clear the direct chat.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{std::nullopt}});
        QTest::qWait(20);
        QVERIFY(bridge.isDirect());
        QCOMPARE(bridge.draftText(), QStringLiteral("follow-up"));

        // DirectConversation(None) followed by Conversation(Some(3)) carries over the draft.
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(3, "+15555550199", false, {}, true, true, true)}});

        QTRY_VERIFY(bridge.hasActiveChat());
        QVERIFY(!bridge.isDirect());
        QCOMPARE(bridge.activeChatId(), qint64(3));
        QCOMPARE(bridge.draftText(), QStringLiteral("follow-up"));

        // DirectConversation(Some) -> Conversation(Some) directly also carries over the draft.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "+15555550188",
                .messages = {},
                .can_send = true,
            }}});
        QTRY_VERIFY(bridge.isDirect());
        bridge.setDraftText(QStringLiteral("direct without none"));
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(4, "+15555550188", false, {}, true, true, true)}});
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        QTRY_VERIFY(bridge.hasActiveChat());
        QCOMPARE(bridge.activeChatId(), qint64(4));
        QCOMPARE(bridge.draftText(), QStringLiteral("direct without none"));

        bridge.loadOlder();
        bridge.loadNewer();
        bridge.jumpToLatest();
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kLoadOlder>(), 1);
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kLoadNewer>(), 1);
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kJumpToLatest>(), 1);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{std::nullopt}});
        QTRY_VERIFY(!bridge.hasActiveChat());
        QVERIFY(!bridge.canSend());
        QCOMPARE(bridge.activeTitle(), QString());

        // Pagination and retry actions are no-ops when no conversation is open.
        bridge.loadOlder();
        bridge.loadNewer();
        bridge.jumpToLatest();
        bridge.retryFailedMessage(1);
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kLoadOlder>(), 1);
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kLoadNewer>(), 1);
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kJumpToLatest>(), 1);
    }

    void attachmentOpenProgressNoticeAndReconnect() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);

        std::vector<tapback_ffi::MessageView> msgs;
        msgs.push_back(makeMessage(
            tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{101}}, false, "photo",
            std::nullopt,
            {tapback_ffi::AttachmentView{
                .kind = tapback_ffi::AttachmentKind::kPhoto,
                .name = "menu.jpg",
                .bytes = 1000,
                .preview = tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}},
            }}));

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(1, "Alex Example", false, std::move(msgs))}});
        QTRY_VERIFY(bridge.hasActiveChat());

        bridge.loadPreview(101, 0);
        bridge.openAttachment(101, 0);
        bridge.loadPreview(101, -1);
        bridge.openAttachment(101, -1);
        bridge.reconnect();
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kLoadPreview>(), 1);
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kOpenAttachment>(), 1);
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kReconnect>(), 0);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
            .message_id = 101,
            .index = 0,
            .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{
                .done = 0,
                .total = 1000,
            }},
        }});
        QTRY_COMPARE(bridge.activityText(), QStringLiteral("Opening menu.jpg…"));

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
            .message_id = 101,
            .index = 0,
            .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{
                .done = 500,
                .total = 1000,
            }},
        }});
        QTRY_COMPARE(bridge.activityText(), QStringLiteral("Copying menu.jpg 50%"));

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
            .message_id = 101,
            .index = 0,
            .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kOpened{}},
        }});
        QTRY_COMPARE(bridge.activityText(), QStringLiteral("Opened menu.jpg"));

        // Unknown attachment key falls back to "attachment" and preserves across updates.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
            .message_id = 888,
            .index = 0,
            .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{
                .done = 0,
                .total = std::nullopt,
            }},
        }});
        QTRY_COMPARE(bridge.activityText(), QStringLiteral("Opening attachment…"));
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
            .message_id = 888,
            .index = 0,
            .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kOpened{}},
        }});
        QTRY_COMPARE(bridge.activityText(), QStringLiteral("Opened attachment"));

        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kNotice{tapback_ffi::Notice::kDatabaseUnavailable}});
        QTRY_COMPARE(bridge.noticeText(),
                     QStringLiteral("Database unreadable (Full Disk Access?)"));

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kOpenChatFailed{.chat_id = 99}});
        QTRY_COMPARE(bridge.activityText(), QStringLiteral("Couldn't open chat"));

        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kLink{tapback_ffi::LinkState{tapback_ffi::LinkState::kFailed{
                tapback_ffi::FailReason{tapback_ffi::FailReason::kImsgNotFound{}}}}}});
        QTRY_VERIFY(bridge.canReconnect());
        QVERIFY(!bridge.linkConnected());
        QCOMPARE(bridge.statusText(), QStringLiteral("imsg not found"));

        bridge.reconnect();
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kReconnect>(), 1);

        // Re-establishing connection clears transient database notice.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        QTRY_VERIFY(bridge.linkConnected());
        QCOMPARE(bridge.noticeText(), QString());

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kEnded{std::nullopt}});
        QTRY_VERIFY(!bridge.linkConnected());
        QCOMPARE(bridge.statusText(), QStringLiteral("Closed"));
        QCOMPARE(bridge.fatalError(), QString());
    }

    void fatalStartupErrorSetsFatalProperty() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);

        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kEnded{std::string("no ssh host configured")}});
        rawPort->pushEndSentinel();

        QTRY_COMPARE(bridge.fatalError(), QStringLiteral("no ssh host configured"));
        QVERIFY(!bridge.linkConnected());
        QVERIFY(!bridge.canSend());
        QVERIFY(!bridge.canReconnect());

        // Exercise FfiSessionPort against a startup-failed FFI session (purely in-memory).
        auto ffiSession = tapback_ffi::Session::open(tapback_ffi::OpenOptions{
            .host = std::string("example.com"),
            .local = true,
            .read_only = false,
            .log_path = std::nullopt,
        });
        auto ffiPort = std::make_unique<FfiSessionPort>(std::move(ffiSession));
        ffiPort->send(tapback_ffi::Action{tapback_ffi::Action::kReconnect{}});
        SessionBridge ffiBridge(std::move(ffiPort), false, nullptr, fixedClock);
        QTRY_VERIFY(!ffiBridge.fatalError().isEmpty());
        QVERIFY(ffiBridge.fatalError().contains(QStringLiteral("--host and --local")));
        ffiBridge.quit();
    }

    void cleanShutdownWhileEventsPending() {
        {
            auto port = std::make_unique<FakeSessionPort>();
            FakeSessionPort *rawPort = port.get();
            SessionBridge bridge(std::move(port), false, nullptr, fixedClock);

            rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
                tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
            rawPort->pushEvent(tapback_ffi::Event{
                tapback_ffi::Event::kChats{{makeChat(1, "Alex Example", false, false, true)}}});
            QTRY_COMPARE(bridge.chats()->count(), 1);
            QVERIFY(bridge.linkConnected());

            // Queue another event right before quit(), then close and verify trailing events
            // after quit() are discarded cleanly without altering state.
            rawPort->pushEvent(
                tapback_ffi::Event{tapback_ffi::Event::kNotice{tapback_ffi::Notice::kSendBlocked}});
            QSignalSpy finishedSpy(&bridge, &SessionBridge::finished);

            bridge.quit();
            QCOMPARE(finishedSpy.count(), 1);
            QCOMPARE(finishedSpy.at(0).at(0).toInt(), 0);
            QVERIFY(rawPort->isClosed());

            // Calling quit() again is idempotent.
            bridge.quit();
            QCOMPARE(finishedSpy.count(), 1);

            QCoreApplication::processEvents();
            QCOMPARE(bridge.noticeText(), QString());
        }

        // Destroying SessionBridge while nextEvent() is blocked closes port and joins cleanly.
        {
            auto port = std::make_unique<FakeSessionPort>();
            SessionBridge bridge(std::move(port), false, nullptr, fixedClock);
        }
    }
};

TAPBACK_OFFSCREEN_TEST_MAIN(SessionBridgeTest)
#include "session_bridge_test.moc"
