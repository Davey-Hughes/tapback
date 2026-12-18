#include "ffi_session_port.h"
#include "formatters.h"
#include "offscreen_main.h"
#include "session_bridge.h"
#include "session_port.h"
#include "window_settings.h"

#include <QByteArray>
#include <QColor>
#include <QCoreApplication>
#include <QDate>
#include <QDateTime>
#include <QFile>
#include <QFileInfo>
#include <QImage>
#include <QList>
#include <QScopeGuard>
#include <QSettings>
#include <QSignalSpy>
#include <QTemporaryDir>
#include <QTest>
#include <QTime>
#include <QTimeZone>
#include <QUrl>

#include <algorithm>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <deque>
#include <functional>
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
        .last_message_preview = std::nullopt,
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
        .thread_id = std::nullopt,
        .thread_reply_count = 0,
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

    using InspectAttachmentFn = std::function<AttachmentInspectResult(const std::string &)>;
    using SaveClipboardImageFn =
        std::function<AttachmentInspectResult(const std::vector<uint8_t> &, const std::string &)>;
    using HandlesMatchFn = std::function<bool(const std::string &, const std::string &)>;
    using ValidateDirectHandleFn = std::function<std::optional<std::string>(const std::string &)>;

    void setInspectAttachmentHandler(InspectAttachmentFn fn) {
        std::lock_guard lock(mutex_);
        inspectAttachmentFn_ = std::move(fn);
    }

    void setSaveClipboardImageHandler(SaveClipboardImageFn fn) {
        std::lock_guard lock(mutex_);
        saveClipboardImageFn_ = std::move(fn);
    }

    void setHandlesMatchHandler(HandlesMatchFn fn) {
        std::lock_guard lock(mutex_);
        handlesMatchFn_ = std::move(fn);
    }

    void setValidateDirectHandleHandler(ValidateDirectHandleFn fn) {
        std::lock_guard lock(mutex_);
        validateDirectHandleFn_ = std::move(fn);
    }

    AttachmentInspectResult inspectAttachment(const std::string &path) override {
        InspectAttachmentFn fn;
        {
            std::lock_guard lock(mutex_);
            fn = inspectAttachmentFn_;
        }
        if (fn) {
            return fn(path);
        }
        return {std::nullopt, QStringLiteral("attachment inspection not configured")};
    }

    AttachmentInspectResult saveClipboardImage(const std::vector<uint8_t> &bytes,
                                               const std::string &ext) override {
        SaveClipboardImageFn fn;
        {
            std::lock_guard lock(mutex_);
            fn = saveClipboardImageFn_;
        }
        if (fn) {
            return fn(bytes, ext);
        }
        return {std::nullopt, QStringLiteral("clipboard save not configured")};
    }

    bool handlesMatch(const std::string &a, const std::string &b) const override {
        HandlesMatchFn fn;
        {
            std::lock_guard lock(mutex_);
            fn = handlesMatchFn_;
        }
        if (fn) {
            return fn(a, b);
        }
        return tapback_ffi::handles_match(a, b);
    }

    std::optional<std::string> validateDirectHandle(const std::string &raw) const override {
        ValidateDirectHandleFn fn;
        {
            std::lock_guard lock(mutex_);
            fn = validateDirectHandleFn_;
        }
        if (fn) {
            return fn(raw);
        }
        return tapback_ffi::validate_direct_handle(raw);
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
    InspectAttachmentFn inspectAttachmentFn_;
    SaveClipboardImageFn saveClipboardImageFn_;
    HandlesMatchFn handlesMatchFn_;
    ValidateDirectHandleFn validateDirectHandleFn_;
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

std::vector<tapback_ffi::Action::kOpenChatAt> openChatAtPayloads(const FakeSessionPort &port) {
    return port.collectActions<tapback_ffi::Action::kOpenChatAt>(
        [](const tapback_ffi::Action &action) -> std::optional<tapback_ffi::Action::kOpenChatAt> {
            if (const auto *o =
                    std::get_if<tapback_ffi::Action::kOpenChatAt>(&action.get_variant())) {
                return *o;
            }
            return std::nullopt;
        });
}

std::vector<tapback_ffi::Action::kSearchMessages>
searchMessagesPayloads(const FakeSessionPort &port) {
    return port.collectActions<tapback_ffi::Action::kSearchMessages>(
        [](const tapback_ffi::Action &action)
            -> std::optional<tapback_ffi::Action::kSearchMessages> {
            if (const auto *s =
                    std::get_if<tapback_ffi::Action::kSearchMessages>(&action.get_variant())) {
                return *s;
            }
            return std::nullopt;
        });
}

std::vector<std::string> startDirectPayloads(const FakeSessionPort &port) {
    return port.collectActions<std::string>(
        [](const tapback_ffi::Action &action) -> std::optional<std::string> {
            if (const auto *s =
                    std::get_if<tapback_ffi::Action::kStartDirect>(&action.get_variant())) {
                return s->to;
            }
            return std::nullopt;
        });
}

std::vector<tapback_ffi::Action::kSendAttachment>
sendAttachmentPayloads(const FakeSessionPort &port) {
    return port.collectActions<tapback_ffi::Action::kSendAttachment>(
        [](const tapback_ffi::Action &action)
            -> std::optional<tapback_ffi::Action::kSendAttachment> {
            if (const auto *s =
                    std::get_if<tapback_ffi::Action::kSendAttachment>(&action.get_variant())) {
                return *s;
            }
            return std::nullopt;
        });
}

tapback_ffi::MessageView
makeTimedMessage(tapback_ffi::MessageKey key, bool fromMe, const std::string &text, int64_t atMs,
                 std::optional<tapback_ffi::SendState> sendState = std::nullopt,
                 std::vector<tapback_ffi::AttachmentView> attachments = {}) {
    tapback_ffi::MessageView msg =
        makeMessage(std::move(key), fromMe, text, sendState, std::move(attachments));
    msg.at = atMs;
    return msg;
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
                 (std::vector<int64_t>{1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12}));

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
            .thread_id = std::nullopt,
            .thread_reply_count = 0,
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

        QSignalSpy focusSpy(&bridge, &SessionBridge::focusComposeRequested);

        // DirectConversation(None) followed by Conversation(Some(3)) carries over the draft and
        // requests compose focus restoration.
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(3, "+15555550199", false, {}, true, true, true)}});

        QTRY_VERIFY(bridge.hasActiveChat());
        QVERIFY(!bridge.isDirect());
        QCOMPARE(bridge.activeChatId(), qint64(3));
        QCOMPARE(bridge.draftText(), QStringLiteral("follow-up"));
        QCOMPARE(focusSpy.count(), 1);

        // DirectConversation(Some) -> Conversation(Some) directly also carries over the draft and
        // requests compose focus restoration.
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
        QCOMPARE(focusSpy.count(), 2);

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

    void ffiSessionPortHelpersForwardToRust() {
        auto ffiSession = tapback_ffi::Session::open(tapback_ffi::OpenOptions{
            .host = std::string("example.com"),
            .local = true,
            .read_only = false,
            .log_path = std::nullopt,
        });
        FfiSessionPort port(std::move(ffiSession));

        QVERIFY(port.handlesMatch("+1 (555) 555-0101", "+15555550101"));
        QVERIFY(!port.handlesMatch("alex@example.com", "sam@example.com"));

        QCOMPARE(port.validateDirectHandle("  +15555550101 "),
                 std::optional<std::string>{"+15555550101"});
        QVERIFY(!port.validateDirectHandle("not-a-handle").has_value());

        QTemporaryDir tempDir;
        QVERIFY(tempDir.isValid());
        const QString tempFilePath = tempDir.filePath(QStringLiteral("sample.png"));
        {
            QFile file(tempFilePath);
            QVERIFY(file.open(QIODevice::WriteOnly));
            QCOMPARE(file.write("\x89PNG\r\n\x1a\n", 8), qint64(8));
        }

        const AttachmentInspectResult validInspect =
            port.inspectAttachment(tempFilePath.toStdString());
        QVERIFY(validInspect.info.has_value());
        QVERIFY(validInspect.error.isEmpty());
        QCOMPARE(validInspect.info->name, std::string("sample.png"));
        QCOMPARE(validInspect.info->bytes, uint64_t(8));
        QCOMPARE(validInspect.info->kind, tapback_ffi::AttachmentKind::kPhoto);

        const AttachmentInspectResult missingInspect =
            port.inspectAttachment(tempDir.filePath(QStringLiteral("missing.png")).toStdString());
        QVERIFY(!missingInspect.info.has_value());
        QVERIFY(!missingInspect.error.isEmpty());

        const AttachmentInspectResult emptyClipboard = port.saveClipboardImage({}, "png");
        QVERIFY(!emptyClipboard.info.has_value());
        QVERIFY(!emptyClipboard.error.isEmpty());

        const QByteArray prevCacheHome = qgetenv("XDG_CACHE_HOME");
        const bool hadPrevCacheHome = qEnvironmentVariableIsSet("XDG_CACHE_HOME");
        const auto restoreCacheHome = qScopeGuard([&] {
            if (hadPrevCacheHome) {
                qputenv("XDG_CACHE_HOME", prevCacheHome);
            } else {
                qunsetenv("XDG_CACHE_HOME");
            }
        });
        qputenv("XDG_CACHE_HOME", tempDir.path().toUtf8());

        const AttachmentInspectResult savedClipboard =
            port.saveClipboardImage({0x89, 0x50, 0x4E, 0x47}, "png");
        QVERIFY(savedClipboard.info.has_value());
        QVERIFY(savedClipboard.error.isEmpty());
        QVERIFY(QFile::exists(QString::fromStdString(savedClipboard.info->path)));
        QCOMPARE(savedClipboard.info->bytes, uint64_t(4));
        QCOMPARE(savedClipboard.info->kind, tapback_ffi::AttachmentKind::kPhoto);
    }

    void unifiedSearchDebounceStaleAndCancel() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(
            std::move(port), false, nullptr, fixedClock, [] { return QImage(); },
            std::chrono::milliseconds(40));

        QVERIFY(bridge.search() != nullptr);
        QVERIFY(bridge.newChat() != nullptr);
        QCOMPARE(bridge.activeSearchQuery(), QString());
        QCOMPARE(bridge.searchMatchCount(), 0);
        QCOMPARE(bridge.currentSearchMatchIndex(), -1);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{
            makeChat(1, "Alex Example", false, false, true, 1000),
            makeChat(2, "Lunch club", false, false, true, 900),
        }}});
        QTRY_COMPARE(bridge.search()->count(), 2);

        // Typing "lu" then "lunch" within debounce window dispatches only "lunch".
        bridge.setSearchQuery(QStringLiteral("lu"));
        QCOMPARE(bridge.search()->query(), QStringLiteral("lu"));
        QCOMPARE(bridge.search()->chatMatchCount(), 1);
        QVERIFY(!bridge.search()->searching());

        bridge.setSearchQuery(QStringLiteral("lunch"));
        QCOMPARE(bridge.search()->query(), QStringLiteral("lunch"));
        QTRY_COMPARE(searchMessagesPayloads(*rawPort).size(), size_t(1));
        QCOMPARE(searchMessagesPayloads(*rawPort)[0].query, std::string("lunch"));
        QVERIFY(!searchMessagesPayloads(*rawPort)[0].chat_id.has_value());
        QVERIFY(bridge.search()->searching());

        // Whitespace-only edit that keeps trimmed query unchanged does not restart or clear.
        bridge.setSearchQuery(QStringLiteral("lunch "));
        QTest::qWait(60);
        QCOMPARE(searchMessagesPayloads(*rawPort).size(), size_t(1));
        QVERIFY(bridge.search()->searching());

        // Stale results for "lu" are ignored.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kSearchResults{
            .query = "lu",
            .results = {tapback_ffi::SearchHitView{
                .chat_id = 1,
                .chat_title = "Alex Example",
                .message_id = 10,
                .sender = std::nullopt,
                .from_me = true,
                .text = "stale lu hit",
                .at = utcMs(2026, 12, 12, 12, 0),
            }},
            .unsupported = false,
            .error = std::nullopt,
        }});
        QTest::qWait(20);
        QVERIFY(bridge.search()->searching());
        QCOMPARE(bridge.search()->messageHitCount(), 0);

        // Matching results for "lunch" populate SearchModel.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kSearchResults{
            .query = "lunch",
            .results =
                {
                    tapback_ffi::SearchHitView{
                        .chat_id = 1,
                        .chat_title = "Alex Example",
                        .message_id = 20,
                        .sender = std::string("Alex Example"),
                        .from_me = false,
                        .text = "Lunch today?",
                        .at = utcMs(2026, 12, 12, 13, 0),
                    },
                    tapback_ffi::SearchHitView{
                        .chat_id = 2,
                        .chat_title = "Lunch club",
                        .message_id = 30,
                        .sender = std::nullopt,
                        .from_me = true,
                        .text = "Lunch spot",
                        .at = utcMs(2026, 12, 12, 13, 30),
                    },
                },
            .unsupported = false,
            .error = std::nullopt,
        }});
        QTRY_VERIFY(!bridge.search()->searching());
        QCOMPARE(bridge.search()->messageHitCount(), 2);
        QCOMPARE(bridge.search()->chatMatchCount(), 1);
        QVERIFY(!bridge.search()->unsupported());
        QCOMPARE(bridge.search()->errorText(), QString());

        // Unsupported and error states propagate cleanly via submitSearchNow().
        bridge.setSearchQuery(QStringLiteral("old"));
        bridge.submitSearchNow();
        QCOMPARE(searchMessagesPayloads(*rawPort).size(), size_t(2));
        QCOMPARE(searchMessagesPayloads(*rawPort)[1].query, std::string("old"));
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kSearchResults{
            .query = "old",
            .results = {},
            .unsupported = true,
            .error = std::nullopt,
        }});
        QTRY_VERIFY(bridge.search()->unsupported());
        QVERIFY(!bridge.search()->searching());
        QCOMPARE(bridge.search()->errorText(), QString());

        bridge.setSearchQuery(QStringLiteral("err"));
        bridge.submitSearchNow();
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kSearchResults{
            .query = "err",
            .results = {},
            .unsupported = false,
            .error = std::string("search failed"),
        }});
        QTRY_COMPARE(bridge.search()->errorText(), QStringLiteral("search failed"));
        QVERIFY(!bridge.search()->unsupported());
        QVERIFY(!bridge.search()->searching());

        // cancelSearch() clears query/results, emits ClearSearch, and drops later stale events.
        bridge.cancelSearch();
        QCOMPARE(bridge.search()->query(), QString());
        QCOMPARE(bridge.search()->messageHitCount(), 0);
        QCOMPARE(bridge.search()->errorText(), QString());
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kClearSearch>(), 1);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kSearchResults{
            .query = "err",
            .results = {tapback_ffi::SearchHitView{
                .chat_id = 1,
                .chat_title = "Alex Example",
                .message_id = 99,
                .sender = std::nullopt,
                .from_me = true,
                .text = "late err hit",
                .at = utcMs(2026, 12, 12, 14, 0),
            }},
            .unsupported = false,
            .error = std::nullopt,
        }});
        QTest::qWait(20);
        QCOMPARE(bridge.search()->messageHitCount(), 0);

        // Clearing query to empty stops debounce, clears results, and emits ClearSearch.
        bridge.setSearchQuery(QStringLiteral("abc"));
        bridge.setSearchQuery(QStringLiteral("   "));
        QTest::qWait(60);
        QCOMPARE(searchMessagesPayloads(*rawPort).size(), size_t(3));
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kClearSearch>(), 2);

        // openSearchRow on a chat row opens the chat and focuses compose; invalid row is no-op.
        QSignalSpy focusSpy(&bridge, &SessionBridge::focusComposeRequested);
        bridge.setSearchQuery(QStringLiteral("lunch"));
        bridge.openSearchRow(-1);
        bridge.openSearchRow(99);
        bridge.openSearchRow(0);
        QCOMPARE(openChatPayloads(*rawPort), (std::vector<int64_t>{2}));
        QCOMPARE(focusSpy.count(), 1);
        QCOMPARE(bridge.search()->query(), QString());
    }

    void openSearchHitJumpsHighlightsStepsAndClears() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(
            std::move(port), false, nullptr, fixedClock, [] { return QImage(); },
            std::chrono::milliseconds(20));

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{
            makeChat(1, "Alex Example", false, false, true, 1000),
            makeChat(2, "Lunch club", false, true, true, 900),
        }}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            1, "Alex Example", false,
            {makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{10}}, false,
                              "hello", utcMs(2026, 12, 12, 10, 0))})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(1));

        // Activate a message hit from SearchModel (chat 2, message 50).
        bridge.setSearchQuery(QStringLiteral("lunch"));
        bridge.submitSearchNow();
        const qint64 t50 = utcMs(2026, 12, 12, 12, 0);
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kSearchResults{
            .query = "lunch",
            .results = {tapback_ffi::SearchHitView{
                .chat_id = 2,
                .chat_title = "Lunch club",
                .message_id = 50,
                .sender = std::string("Sam Example"),
                .from_me = false,
                .text = "lunch at noon",
                .at = t50,
            }},
            .unsupported = false,
            .error = std::nullopt,
        }});
        QTRY_COMPARE(bridge.search()->messageHitCount(), 1);

        QSignalSpy scrollSpy(&bridge, &SessionBridge::scrollToMessageRequested);
        QSignalSpy highlightSpy(&bridge, &SessionBridge::searchHighlightChanged);

        // Row 0 is chat "Lunch club", row 1 is message hit 50.
        bridge.openSearchRow(1);
        QCOMPARE(openChatAtPayloads(*rawPort).size(), size_t(1));
        QCOMPARE(openChatAtPayloads(*rawPort)[0].chat_id, int64_t(2));
        QCOMPARE(openChatAtPayloads(*rawPort)[0].message_id, int64_t(50));
        QCOMPARE(openChatAtPayloads(*rawPort)[0].at, t50);
        QCOMPARE(bridge.activeSearchQuery(), QStringLiteral("lunch"));
        QCOMPARE(bridge.search()->query(), QStringLiteral("lunch"));
        QCOMPARE(bridge.search()->messageHitCount(), 1);
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kClearSearch>(), 0);

        // Anchored page arrives with loading_newer = true.
        tapback_ffi::ConversationView initialAnchored = makeConversation(
            2, "Lunch club", true,
            {
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{40}}, false,
                                 "early lunch", utcMs(2026, 12, 12, 11, 0)),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{50}}, false,
                                 "lunch at noon", t50),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{60}}, true,
                                 "lunch dessert", utcMs(2026, 12, 12, 12, 30)),
            },
            true, true, true);
        initialAnchored.loading_newer = true;
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{initialAnchored}});

        QTRY_COMPARE(scrollSpy.count(), 1);
        QCOMPARE(scrollSpy.at(0).at(0).toInt(), 1);
        QCOMPARE(bridge.activeChatId(), qint64(2));
        QVERIFY(bridge.hasNewer());
        QCOMPARE(bridge.activeSearchQuery(), QStringLiteral("lunch"));
        QCOMPARE(bridge.searchMatchCount(), 3);
        QCOMPARE(bridge.currentSearchMatchIndex(), 1);
        QVERIFY(bridge.messages()->index(0, 0).data(MessagesModel::IsSearchMatchRole).toBool());
        QVERIFY(
            !bridge.messages()->index(0, 0).data(MessagesModel::IsCurrentSearchMatchRole).toBool());
        QVERIFY(bridge.messages()->index(1, 0).data(MessagesModel::IsSearchMatchRole).toBool());
        QVERIFY(
            bridge.messages()->index(1, 0).data(MessagesModel::IsCurrentSearchMatchRole).toBool());
        QVERIFY(bridge.messages()->index(2, 0).data(MessagesModel::IsSearchMatchRole).toBool());

        // Newer context page finishes (loading_newer = false) and shifts message 50 to row 2.
        tapback_ffi::ConversationView settledAnchored = makeConversation(
            2, "Lunch club", true,
            {
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{30}}, false,
                                 "lunch prep", utcMs(2026, 12, 12, 10, 30)),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{40}}, false,
                                 "early lunch", utcMs(2026, 12, 12, 11, 0)),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{50}}, false,
                                 "lunch at noon", t50),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{60}}, true,
                                 "lunch dessert", utcMs(2026, 12, 12, 12, 30)),
            },
            true, true, true);
        settledAnchored.loading_newer = false;
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{settledAnchored}});

        QTRY_COMPARE(scrollSpy.count(), 2);
        QCOMPARE(scrollSpy.at(1).at(0).toInt(), 2);
        QCOMPARE(bridge.searchMatchCount(), 4);
        QCOMPARE(bridge.currentSearchMatchIndex(), 2);

        // Step forward -> wraps around, step backward -> wraps around.
        bridge.stepSearchMatch(true);
        QCOMPARE(bridge.currentSearchMatchIndex(), 3);
        QCOMPARE(scrollSpy.count(), 3);
        QCOMPARE(scrollSpy.at(2).at(0).toInt(), 3);

        bridge.stepSearchMatch(true);
        QCOMPARE(bridge.currentSearchMatchIndex(), 0);
        QCOMPARE(scrollSpy.count(), 4);
        QCOMPARE(scrollSpy.at(3).at(0).toInt(), 0);

        bridge.stepSearchMatch(false);
        QCOMPARE(bridge.currentSearchMatchIndex(), 3);
        QCOMPARE(scrollSpy.count(), 5);
        QCOMPARE(scrollSpy.at(4).at(0).toInt(), 3);
        QVERIFY(
            bridge.messages()->index(3, 0).data(MessagesModel::IsCurrentSearchMatchRole).toBool());

        // Opening a hit already loaded in the active chat jumps immediately without OpenChatAt.
        bridge.openSearchHit(2, 40, utcMs(2026, 12, 12, 11, 0), QStringLiteral("lunch"));
        QCOMPARE(openChatAtPayloads(*rawPort).size(), size_t(1));
        QCOMPARE(bridge.currentSearchMatchIndex(), 1);
        QCOMPARE(scrollSpy.count(), 6);
        QCOMPARE(scrollSpy.at(5).at(0).toInt(), 1);

        // Missing target falls back to first matching message once !loading_newer.
        bridge.openSearchHit(1, 999, utcMs(2026, 12, 12, 14, 0), QStringLiteral("lunch"));
        QCOMPARE(openChatAtPayloads(*rawPort).size(), size_t(2));
        tapback_ffi::ConversationView chat1Loading = makeConversation(
            1, "Alex Example", false,
            {makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{10}}, false,
                              "unrelated", utcMs(2026, 12, 12, 10, 0))},
            false, true, true);
        chat1Loading.loading_newer = true;
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{chat1Loading}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(1));
        QCOMPARE(scrollSpy.count(), 6);

        tapback_ffi::ConversationView chat1Loaded = makeConversation(
            1, "Alex Example", false,
            {
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{10}}, false,
                                 "unrelated", utcMs(2026, 12, 12, 10, 0)),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{20}}, true,
                                 "lunch fallback", utcMs(2026, 12, 12, 14, 5)),
            },
            false, false, true);
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{chat1Loaded}});
        QTRY_COMPARE(scrollSpy.count(), 7);
        QCOMPARE(scrollSpy.at(6).at(0).toInt(), 1);
        QCOMPARE(bridge.currentSearchMatchIndex(), 0);

        // Missing target with no matching text falls back to closest timestamp row.
        bridge.openSearchHit(1, 998, utcMs(2026, 12, 12, 10, 1), QStringLiteral("absent"));
        QCOMPARE(openChatAtPayloads(*rawPort).size(), size_t(3));
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{chat1Loaded}});
        QTRY_COMPARE(scrollSpy.count(), 8);
        QCOMPARE(scrollSpy.at(7).at(0).toInt(), 0);
        QCOMPARE(bridge.searchMatchCount(), 0);
        QCOMPARE(bridge.currentSearchMatchIndex(), -1);
        bridge.stepSearchMatch(true);
        QCOMPARE(bridge.currentSearchMatchIndex(), -1);

        // Same-chat update preserves highlights & clamps index; switching chats clears highlights.
        bridge.openSearchHit(1, 20, utcMs(2026, 12, 12, 14, 5), QStringLiteral("lunch"));
        QCOMPARE(bridge.searchMatchCount(), 1);
        QCOMPARE(bridge.currentSearchMatchIndex(), 0);
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            1, "Alex Example", false,
            {makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{30}}, true,
                              "new lunch", utcMs(2026, 12, 12, 14, 10))})}});
        QTRY_COMPARE(bridge.messages()->count(), 1);
        QCOMPARE(bridge.activeSearchQuery(), QStringLiteral("lunch"));
        QCOMPARE(bridge.searchMatchCount(), 1);
        QCOMPARE(bridge.currentSearchMatchIndex(), 0);

        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(2, "Lunch club", true, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(2));
        QCOMPARE(bridge.activeSearchQuery(), QString());
        QCOMPARE(bridge.searchMatchCount(), 0);
        QCOMPARE(bridge.currentSearchMatchIndex(), -1);

        // Empty non-loading conversation clears pendingSearchJump cleanly.
        bridge.openSearchHit(1, 997, t50, QStringLiteral("lunch"));
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(1));
        QCOMPARE(bridge.searchMatchCount(), 0);

        // clearSearchHighlight clears active query, counts, and MessagesModel roles.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{chat1Loaded}});
        QTRY_COMPARE(bridge.messages()->count(), 2);
        bridge.openSearchHit(1, 20, utcMs(2026, 12, 12, 14, 5), QStringLiteral("lunch"));
        QCOMPARE(bridge.searchMatchCount(), 1);
        QCOMPARE(bridge.currentSearchMatchIndex(), 0);
        highlightSpy.clear();
        bridge.clearSearchHighlight();
        QCOMPARE(highlightSpy.count(), 1);
        QCOMPARE(bridge.activeSearchQuery(), QString());
        QCOMPARE(bridge.searchMatchCount(), 0);
        QCOMPARE(bridge.currentSearchMatchIndex(), -1);
        QVERIFY(!bridge.messages()->index(1, 0).data(MessagesModel::IsSearchMatchRole).toBool());

        // Failed OpenChatAt clears active search highlight on the previous chat.
        bridge.openSearchHit(99, 500, t50, QStringLiteral("lunch"));
        QCOMPARE(bridge.activeSearchQuery(), QStringLiteral("lunch"));
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kOpenChatFailed{.chat_id = 99}});
        QTRY_COMPARE(bridge.activeSearchQuery(), QString());
        QCOMPARE(bridge.searchMatchCount(), 0);
        QCOMPARE(bridge.currentSearchMatchIndex(), -1);
    }

    void newChatStartCloseAndDirectTransitionCarriesAttachments() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        QTemporaryDir tempDir;
        QVERIFY(tempDir.isValid());
        const QString pic1Path = tempDir.filePath(QStringLiteral("pic1.png"));
        const QString doc2Path = tempDir.filePath(QStringLiteral("doc2.pdf"));
        rawPort->setInspectAttachmentHandler(
            [&](const std::string &path) -> AttachmentInspectResult {
                if (path == pic1Path.toStdString()) {
                    return {tapback_ffi::StagedAttachmentInfo{
                                .path = path,
                                .name = "pic1.png",
                                .bytes = 1024,
                                .kind = tapback_ffi::AttachmentKind::kPhoto,
                            },
                            QString()};
                }
                if (path == doc2Path.toStdString()) {
                    return {tapback_ffi::StagedAttachmentInfo{
                                .path = path,
                                .name = "doc2.pdf",
                                .bytes = 4096,
                                .kind = tapback_ffi::AttachmentKind::kFile,
                            },
                            QString()};
                }
                return {std::nullopt, QStringLiteral("file not found")};
            });

        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{
            makeChat(1, "Alex Example", false, false, true, 1000),
            makeChat(2, "Weekend plans", false, true, true, 900),
        }}});
        QTRY_COMPARE(bridge.newChat()->count(), 1);

        // Invalid direct handle returns false and emits no action.
        QVERIFY(!bridge.startDirectChat(QStringLiteral("not a handle")));
        QVERIFY(startDirectPayloads(*rawPort).empty());
        QVERIFY(!bridge.openNewChatRow(-1));
        QVERIFY(!bridge.openNewChatRow(5));

        // Valid handle via openNewChatRow emits StartDirect; existing row emits OpenChat.
        QSignalSpy focusSpy(&bridge, &SessionBridge::focusComposeRequested);
        bridge.newChat()->setQuery(QStringLiteral(" +15555550199 "));
        QCOMPARE(bridge.newChat()->count(), 1);
        QVERIFY(bridge.openNewChatRow(0));
        QCOMPARE(startDirectPayloads(*rawPort), (std::vector<std::string>{"+15555550199"}));
        QCOMPARE(focusSpy.count(), 1);

        bridge.newChat()->setQuery(QStringLiteral("Alex"));
        QCOMPARE(bridge.newChat()->count(), 1);
        QVERIFY(bridge.openNewChatRow(0));
        QCOMPARE(openChatPayloads(*rawPort), (std::vector<int64_t>{1}));
        QCOMPARE(focusSpy.count(), 2);

        // Direct start/close actions.
        QVERIFY(bridge.startDirectChat(QStringLiteral(" +15555550199 ")));
        QCOMPARE(startDirectPayloads(*rawPort),
                 (std::vector<std::string>{"+15555550199", "+15555550199"}));
        bridge.closeDirectChat();
        QCOMPARE(rawPort->countActions<tapback_ffi::Action::kCloseDirect>(), 1);

        // Direct compose: send attachment + stage follow-up draft & attachment -> transition to
        // chat 42.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "+15555550199",
                .messages = {},
                .can_send = true,
            }}});
        QTRY_VERIFY(bridge.isDirect());

        QVERIFY(bridge.stageAttachmentFile(pic1Path));
        bridge.setDraftText(QStringLiteral("first caption"));
        bridge.sendCurrentDraft();
        QCOMPARE(sendAttachmentPayloads(*rawPort).size(), size_t(1));
        QCOMPARE(sendAttachmentPayloads(*rawPort)[0].path, pic1Path.toStdString());
        QCOMPARE(sendAttachmentPayloads(*rawPort)[0].text,
                 std::optional<std::string>{"first caption"});

        QVERIFY(bridge.stageAttachmentFile(doc2Path));
        bridge.setDraftText(QStringLiteral("follow-up draft"));

        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            42, "+15555550199", false,
            {makeMessage(
                tapback_ffi::MessageKey{tapback_ffi::MessageKey::kLocal{77}}, true, "first caption",
                tapback_ffi::SendState::kNotSent,
                {tapback_ffi::AttachmentView{
                    .kind = tapback_ffi::AttachmentKind::kPhoto,
                    .name = "pic1.png",
                    .bytes = 1024,
                    .preview = tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}},
                }})},
            false, false, true)}});

        QTRY_VERIFY(bridge.hasActiveChat());
        QVERIFY(!bridge.isDirect());
        QCOMPARE(bridge.activeChatId(), qint64(42));
        QCOMPARE(bridge.draftText(), QStringLiteral("follow-up draft"));
        QVERIFY(bridge.hasStagedAttachment());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("doc2.pdf"));

        // Remapped pending sent attachment lets retryFailedMessage(77) re-stage pic1.png.
        bridge.clearStagedAttachment();
        bridge.setDraftText(QString());
        QVERIFY(!bridge.hasStagedAttachment());
        bridge.retryFailedMessage(77);
        QCOMPARE(bridge.draftText(), QStringLiteral("first caption"));
        QVERIFY(bridge.hasStagedAttachment());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("pic1.png"));
        QCOMPARE(bridge.stagedAttachmentPath(), pic1Path);

        // Abandoned direct chat (a): closeDirectChat() while isDirect_ == true does not leak
        // draft or staged attachment into the next opened real chat.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "+15555550177",
                .messages = {},
                .can_send = true,
            }}});
        QTRY_VERIFY(bridge.isDirect());
        QVERIFY(bridge.stageAttachmentFile(doc2Path));
        bridge.setDraftText(QStringLiteral("abandoned close draft"));
        bridge.closeDirectChat();
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(1));
        QVERIFY(!bridge.isDirect());
        QCOMPARE(bridge.draftText(), QString());
        QVERIFY(!bridge.hasStagedAttachment());

        // Abandoned direct chat (b1): openChat(1) from active direct chat followed by
        // DirectConversation(None) -> Conversation(Some(1)) does not leak draft/attachment.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "+15555550177",
                .messages = {},
                .can_send = true,
            }}});
        QTRY_VERIFY(bridge.isDirect());
        QCOMPARE(bridge.draftText(), QStringLiteral("abandoned close draft"));
        QVERIFY(bridge.hasStagedAttachment());
        bridge.openChat(1);
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(1));
        QVERIFY(!bridge.isDirect());
        QCOMPARE(bridge.draftText(), QString());
        QVERIFY(!bridge.hasStagedAttachment());

        // Abandoned direct chat (b2): openSearchHit() from active direct chat does not leak.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "+15555550177",
                .messages = {},
                .can_send = true,
            }}});
        QTRY_VERIFY(bridge.isDirect());
        bridge.openSearchHit(2, 50, utcMs(2026, 12, 12, 12, 0), QStringLiteral("lunch"));
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(2, "Weekend plans", true, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(2));
        QVERIFY(!bridge.isDirect());
        QCOMPARE(bridge.draftText(), QString());
        QVERIFY(!bridge.hasStagedAttachment());

        // Abandoned direct chat (b3): openChat(1) when Conversation arrives before
        // DirectConversation(None) also does not leak.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "+15555550177",
                .messages = {},
                .can_send = true,
            }}});
        QTRY_VERIFY(bridge.isDirect());
        bridge.openChat(1);
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(1));
        QVERIFY(!bridge.isDirect());
        QCOMPARE(bridge.draftText(), QString());
        QVERIFY(!bridge.hasStagedAttachment());

        // Abandoned direct chat (b4): startDirectChat() switching to another handle/chat does not
        // leak previous direct chat's draft or attachment.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "+15555550177",
                .messages = {},
                .can_send = true,
            }}});
        QTRY_VERIFY(bridge.isDirect());
        QVERIFY(bridge.startDirectChat(QStringLiteral("+15555550101")));
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(1));
        QVERIFY(!bridge.isDirect());
        QCOMPARE(bridge.draftText(), QString());
        QVERIFY(!bridge.hasStagedAttachment());

        // Subsequent legitimate direct chat send -> DirectConversation(None) ->
        // Conversation(Some(43)) STILL carries over follow-up draft, attachment, and sent history.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "+15555550188",
                .messages = {},
                .can_send = true,
            }}});
        QTRY_VERIFY(bridge.isDirect());
        QVERIFY(bridge.stageAttachmentFile(pic1Path));
        bridge.setDraftText(QStringLiteral("second caption"));
        bridge.sendCurrentDraft();
        QVERIFY(bridge.stageAttachmentFile(doc2Path));
        bridge.setDraftText(QStringLiteral("carried after non-leak"));

        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            43, "+15555550188", false,
            {makeMessage(
                tapback_ffi::MessageKey{tapback_ffi::MessageKey::kLocal{78}}, true,
                "second caption", tapback_ffi::SendState::kNotSent,
                {tapback_ffi::AttachmentView{
                    .kind = tapback_ffi::AttachmentKind::kPhoto,
                    .name = "pic1.png",
                    .bytes = 1024,
                    .preview = tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}},
                }})},
            false, false, true)}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(43));
        QVERIFY(!bridge.isDirect());
        QCOMPARE(bridge.draftText(), QStringLiteral("carried after non-leak"));
        QVERIFY(bridge.hasStagedAttachment());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("doc2.pdf"));
        bridge.clearStagedAttachment();
        bridge.setDraftText(QString());
        bridge.retryFailedMessage(78);
        QCOMPARE(bridge.draftText(), QStringLiteral("second caption"));
        QVERIFY(bridge.hasStagedAttachment());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("pic1.png"));
    }

    void stageAttachmentFileUrlDropAndClipboard() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        QTemporaryDir tempDir;
        QVERIFY(tempDir.isValid());
        const QString photoPath = tempDir.filePath(QStringLiteral("photo.png"));
        const QString docPath = tempDir.filePath(QStringLiteral("notes.txt"));
        const QString clipPath = tempDir.filePath(QStringLiteral("clipboard-1.png"));

        rawPort->setInspectAttachmentHandler(
            [&](const std::string &path) -> AttachmentInspectResult {
                if (path == photoPath.toStdString()) {
                    return {tapback_ffi::StagedAttachmentInfo{
                                .path = path,
                                .name = "photo.png",
                                .bytes = 2048,
                                .kind = tapback_ffi::AttachmentKind::kPhoto,
                            },
                            QString()};
                }
                if (path == docPath.toStdString()) {
                    return {tapback_ffi::StagedAttachmentInfo{
                                .path = path,
                                .name = "notes.txt",
                                .bytes = 512,
                                .kind = tapback_ffi::AttachmentKind::kFile,
                            },
                            QString()};
                }
                return {std::nullopt, QStringLiteral("missing file")};
            });

        std::vector<uint8_t> capturedBytes;
        std::string capturedExt;
        bool failClipboardSave = false;
        rawPort->setSaveClipboardImageHandler(
            [&](const std::vector<uint8_t> &bytes,
                const std::string &ext) -> AttachmentInspectResult {
                capturedBytes = bytes;
                capturedExt = ext;
                if (failClipboardSave) {
                    return {std::nullopt, QStringLiteral("clipboard write failed")};
                }
                return {tapback_ffi::StagedAttachmentInfo{
                            .path = clipPath.toStdString(),
                            .name = "clipboard-1.png",
                            .bytes = bytes.size(),
                            .kind = tapback_ffi::AttachmentKind::kPhoto,
                        },
                        QString()};
            });

        QImage clipboardImage;
        int clipboardReadCount = 0;
        SessionBridge bridge(std::move(port), false, nullptr, fixedClock,
                             [&clipboardImage, &clipboardReadCount] {
                                 ++clipboardReadCount;
                                 return clipboardImage;
                             });

        // Disconnected refuses staging and does not touch the clipboard reader.
        QVERIFY(!bridge.stageAttachmentFile(photoPath));
        QVERIFY(!bridge.pasteClipboardImage());
        QCOMPARE(clipboardReadCount, 0);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_VERIFY(bridge.canSend());

        QSignalSpy stagedSpy(&bridge, &SessionBridge::stagedAttachmentChanged);
        QSignalSpy focusSpy(&bridge, &SessionBridge::focusComposeRequested);

        // Stage photo via file path.
        QVERIFY(bridge.stageAttachmentFile(photoPath));
        QCOMPARE(stagedSpy.count(), 1);
        QCOMPARE(focusSpy.count(), 1);
        QVERIFY(bridge.hasStagedAttachment());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("photo.png"));
        QCOMPARE(bridge.stagedAttachmentSizeText(), QStringLiteral("2 KB"));
        QCOMPARE(bridge.stagedAttachmentKind(), QStringLiteral("photo"));
        QCOMPARE(bridge.stagedAttachmentPath(), photoPath);
        QCOMPARE(bridge.stagedAttachmentPreviewUrl(), QUrl::fromLocalFile(photoPath));

        // Stage generic file via file:// URL clears preview URL.
        QVERIFY(bridge.stageAttachmentUrl(QUrl::fromLocalFile(docPath)));
        QCOMPARE(stagedSpy.count(), 2);
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("notes.txt"));
        QCOMPARE(bridge.stagedAttachmentSizeText(), QStringLiteral("512 B"));
        QCOMPARE(bridge.stagedAttachmentKind(), QStringLiteral("file"));
        QCOMPARE(bridge.stagedAttachmentPreviewUrl(), QUrl());

        // Invalid path / non-local URL reports error and preserves existing staged file.
        QVERIFY(!bridge.stageAttachmentFile(tempDir.filePath(QStringLiteral("absent.png"))));
        QCOMPARE(bridge.activityText(), QStringLiteral("missing file"));
        QVERIFY(bridge.hasStagedAttachment());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("notes.txt"));

        QVERIFY(!bridge.stageAttachmentUrl(QUrl(QStringLiteral("https://example.com/file.png"))));
        QCOMPARE(bridge.activityText(), QStringLiteral("Only local files can be attached"));
        QVERIFY(!bridge.stageDroppedUrls({QUrl(QStringLiteral("https://example.com/file.png"))}));
        QCOMPARE(bridge.activityText(), QStringLiteral("Only local files can be attached"));
        QVERIFY(bridge.hasStagedAttachment());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("notes.txt"));

        // Drop containing non-local followed by local picks the first local file.
        QVERIFY(bridge.stageDroppedUrls({
            QUrl(QStringLiteral("https://example.com/file.png")),
            QUrl::fromLocalFile(photoPath),
        }));
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("photo.png"));

        // Per-chat isolation and clearStagedAttachment().
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(2, "Sam Example", false, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(2));
        QVERIFY(!bridge.hasStagedAttachment());
        QVERIFY(bridge.stageAttachmentFile(docPath));
        QVERIFY(bridge.hasStagedAttachment());
        bridge.clearStagedAttachment();
        QVERIFY(!bridge.hasStagedAttachment());

        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(1));
        QVERIFY(bridge.hasStagedAttachment());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("photo.png"));

        // Clipboard image: null image returns false for text paste fallthrough.
        QVERIFY(!bridge.pasteClipboardImage());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("photo.png"));

        // Valid QImage encodes PNG and stages via saveClipboardImage.
        QImage synthetic(4, 4, QImage::Format_RGBA8888);
        synthetic.fill(Qt::red);
        clipboardImage = synthetic;
        QVERIFY(bridge.pasteClipboardImage());
        QCOMPARE(capturedExt, std::string("png"));
        QVERIFY(capturedBytes.size() >= 8);
        QCOMPARE(capturedBytes[0], uint8_t(0x89));
        QCOMPARE(capturedBytes[1], uint8_t(0x50));
        QCOMPARE(capturedBytes[2], uint8_t(0x4E));
        QCOMPARE(capturedBytes[3], uint8_t(0x47));
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("clipboard-1.png"));
        QCOMPARE(bridge.stagedAttachmentKind(), QStringLiteral("photo"));

        // Clipboard save failure sets activityText, preserves prior attachment, and returns true.
        failClipboardSave = true;
        QVERIFY(bridge.pasteClipboardImage());
        QCOMPARE(bridge.activityText(), QStringLiteral("clipboard write failed"));
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("clipboard-1.png"));

        // Disconnecting prevents clipboard paste (before reading clipboard) and file staging.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kLink{tapback_ffi::LinkState{tapback_ffi::LinkState::kFailed{
                tapback_ffi::FailReason{tapback_ffi::FailReason::kSshNotFound{}}}}}});
        QTRY_VERIFY(!bridge.canSend());
        const int readsBeforeDisconnect = clipboardReadCount;
        QVERIFY(!bridge.pasteClipboardImage());
        QCOMPARE(clipboardReadCount, readsBeforeDisconnect);
        QVERIFY(!bridge.stageAttachmentFile(photoPath));
        QCOMPARE(bridge.activityText(), QStringLiteral("Disconnected — cannot attach"));

        // Non-writable conversation refuses attachment staging when connected.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(3, "Blocked", false, {}, false, false, false)}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(3));
        QVERIFY(!bridge.stageAttachmentFile(photoPath));
        QCOMPARE(bridge.activityText(), QStringLiteral("Cannot send in this chat"));

        // Closing prevents non-local URL activity updates and clipboard reads.
        bridge.quit();
        QVERIFY(
            !bridge.stageAttachmentUrl(QUrl(QStringLiteral("https://example.com/after-quit.png"))));
        QCOMPARE(bridge.activityText(), QStringLiteral("Cannot send in this chat"));
        QVERIFY(!bridge.pasteClipboardImage());
        QCOMPARE(clipboardReadCount, readsBeforeDisconnect);

        // Read-only session rejects attachment staging.
        auto roPort = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawRoPort = roPort.get();
        SessionBridge roBridge(std::move(roPort), true, nullptr, fixedClock);
        rawRoPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawRoPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_VERIFY(roBridge.hasActiveChat());
        QVERIFY(!roBridge.stageAttachmentFile(photoPath));
        QVERIFY(!roBridge.activityText().isEmpty());
    }

    void sendAttachmentAndRetryFailedAttachment() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        QTemporaryDir tempDir;
        QVERIFY(tempDir.isValid());
        const QString photoPath = tempDir.filePath(QStringLiteral("photo.png"));
        const QString docPath = tempDir.filePath(QStringLiteral("doc.pdf"));
        bool docExists = true;

        rawPort->setInspectAttachmentHandler(
            [&](const std::string &path) -> AttachmentInspectResult {
                if (path == photoPath.toStdString()) {
                    return {tapback_ffi::StagedAttachmentInfo{
                                .path = path,
                                .name = "photo.png",
                                .bytes = 1500,
                                .kind = tapback_ffi::AttachmentKind::kPhoto,
                            },
                            QString()};
                }
                if (path == docPath.toStdString() && docExists) {
                    return {tapback_ffi::StagedAttachmentInfo{
                                .path = path,
                                .name = "doc.pdf",
                                .bytes = 3200,
                                .kind = tapback_ffi::AttachmentKind::kFile,
                            },
                            QString()};
                }
                const QString qPath = QString::fromStdString(path);
                if (qPath.startsWith(tempDir.filePath(QStringLiteral("batch-")))) {
                    const std::string name = QFileInfo(qPath).fileName().toStdString();
                    return {tapback_ffi::StagedAttachmentInfo{
                                .path = path,
                                .name = name,
                                .bytes = 1500,
                                .kind = tapback_ffi::AttachmentKind::kPhoto,
                            },
                            QString()};
                }
                return {std::nullopt, QStringLiteral("no such file")};
            });

        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_VERIFY(bridge.canSend());

        // Attachment-only send (whitespace draft turns into std::nullopt caption).
        QVERIFY(bridge.stageAttachmentFile(photoPath));
        bridge.setDraftText(QStringLiteral("   "));
        bridge.sendCurrentDraft();
        QVERIFY(!bridge.hasStagedAttachment());
        QCOMPARE(bridge.draftText(), QString());

        // Caption + attachment send.
        QVERIFY(bridge.stageAttachmentFile(docPath));
        bridge.setDraftText(QStringLiteral("please review"));
        bridge.sendCurrentDraft();
        QVERIFY(!bridge.hasStagedAttachment());
        QCOMPARE(bridge.draftText(), QString());

        const auto sent = sendAttachmentPayloads(*rawPort);
        QCOMPARE(sent.size(), size_t(2));
        QCOMPARE(sent[0].path, photoPath.toStdString());
        QVERIFY(!sent[0].text.has_value());
        QCOMPARE(sent[1].path, docPath.toStdString());
        QCOMPARE(sent[1].text, std::optional<std::string>{"please review"});

        // Echo failed Local rows.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            1, "Alex Example", false,
            {
                makeMessage(
                    tapback_ffi::MessageKey{tapback_ffi::MessageKey::kLocal{10}}, true, "",
                    tapback_ffi::SendState::kNotSent,
                    {tapback_ffi::AttachmentView{
                        .kind = tapback_ffi::AttachmentKind::kPhoto,
                        .name = "photo.png",
                        .bytes = 1500,
                        .preview = tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}},
                    }}),
                makeMessage(
                    tapback_ffi::MessageKey{tapback_ffi::MessageKey::kLocal{11}}, true,
                    "please review", tapback_ffi::SendState::kMaybeSent,
                    {tapback_ffi::AttachmentView{
                        .kind = tapback_ffi::AttachmentKind::kFile,
                        .name = "doc.pdf",
                        .bytes = 3200,
                        .preview = tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}},
                    }}),
            })}});
        QTRY_COMPARE(bridge.messages()->count(), 2);

        QSignalSpy focusSpy(&bridge, &SessionBridge::focusComposeRequested);

        // Attachment-only failed send still re-stages the file.
        bridge.retryFailedMessage(10);
        QVERIFY(bridge.hasStagedAttachment());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("photo.png"));
        QCOMPARE(bridge.draftText(), QString());
        QCOMPARE(focusSpy.count(), 1);

        // Caption + attachment failed send restores both caption and staged file.
        bridge.clearStagedAttachment();
        bridge.retryFailedMessage(11);
        QCOMPARE(bridge.draftText(), QStringLiteral("please review"));
        QVERIFY(bridge.hasStagedAttachment());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("doc.pdf"));
        QCOMPARE(focusSpy.count(), 2);

        // Missing local file on retry reports error in activityText while still restoring caption.
        bridge.clearStagedAttachment();
        bridge.setDraftText(QString());
        docExists = false;
        bridge.retryFailedMessage(11);
        QCOMPARE(bridge.draftText(), QStringLiteral("please review"));
        QVERIFY(!bridge.hasStagedAttachment());
        QVERIFY(bridge.activityText().contains(QStringLiteral("no such file")));
        QCOMPARE(focusSpy.count(), 3);

        // History cap (64): sending > 64 attachments evicts oldest pending & stored entries.
        bridge.setDraftText(QString());
        std::vector<tapback_ffi::MessageView> echoedBatch;
        echoedBatch.push_back(makeMessage(
            tapback_ffi::MessageKey{tapback_ffi::MessageKey::kLocal{10}}, true, "",
            tapback_ffi::SendState::kNotSent,
            {tapback_ffi::AttachmentView{
                .kind = tapback_ffi::AttachmentKind::kPhoto,
                .name = "photo.png",
                .bytes = 1500,
                .preview = tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}},
            }}));
        for (int i = 0; i < 65; ++i) {
            const QString batchName = QStringLiteral("batch-%1.png").arg(i);
            const QString batchPath = tempDir.filePath(batchName);
            QVERIFY(bridge.stageAttachmentFile(batchPath));
            bridge.sendCurrentDraft();
            echoedBatch.push_back(makeMessage(
                tapback_ffi::MessageKey{
                    tapback_ffi::MessageKey::kLocal{static_cast<uint64_t>(100 + i)}},
                true, "", tapback_ffi::SendState::kNotSent,
                {tapback_ffi::AttachmentView{
                    .kind = tapback_ffi::AttachmentKind::kPhoto,
                    .name = batchName.toStdString(),
                    .bytes = 1500,
                    .preview = tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}},
                }}));
        }
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(1, "Alex Example", false, std::move(echoedBatch))}});
        QTRY_COMPARE(bridge.messages()->count(), 66);

        // Local 100 was evicted from pendingSentAttachments_; local 10 was evicted from
        // sentAttachmentPaths_; local 164 (batch-64.png) is retained.
        bridge.retryFailedMessage(100);
        QVERIFY(!bridge.hasStagedAttachment());
        bridge.retryFailedMessage(10);
        QVERIFY(!bridge.hasStagedAttachment());
        bridge.retryFailedMessage(164);
        QVERIFY(bridge.hasStagedAttachment());
        QCOMPARE(bridge.stagedAttachmentName(), QStringLiteral("batch-64.png"));
    }

    void scrollToBottomSignalsOnSendAndLiveTailTransition() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        QTemporaryDir tempDir;
        QVERIFY(tempDir.isValid());
        const QString photoPath = tempDir.filePath(QStringLiteral("pic.png"));
        rawPort->setInspectAttachmentHandler(
            [&](const std::string &path) -> AttachmentInspectResult {
                if (path == photoPath.toStdString()) {
                    return {tapback_ffi::StagedAttachmentInfo{
                                .path = path,
                                .name = "pic.png",
                                .bytes = 512,
                                .kind = tapback_ffi::AttachmentKind::kPhoto,
                            },
                            QString()};
                }
                return {std::nullopt, QStringLiteral("missing")};
            });

        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);
        QSignalSpy bottomSpy(&bridge, &SessionBridge::scrollToBottomRequested);
        QSignalSpy messageSpy(&bridge, &SessionBridge::scrollToMessageRequested);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_VERIFY(bridge.canSend());
        QCOMPARE(bottomSpy.count(), 0);

        // Whitespace draft does not send or request bottom scroll.
        bridge.setDraftText(QStringLiteral("   "));
        bridge.sendCurrentDraft();
        QCOMPARE(bottomSpy.count(), 0);

        // Sending text and sending an attachment both request scrolling to the bottom.
        bridge.setDraftText(QStringLiteral("hello"));
        bridge.sendCurrentDraft();
        QCOMPARE(bottomSpy.count(), 1);

        QVERIFY(bridge.stageAttachmentFile(photoPath));
        bridge.sendCurrentDraft();
        QCOMPARE(bottomSpy.count(), 2);

        // Viewing older history (hasNewer = true): sending while anchored still requests scroll to
        // bottom immediately, and transitioning hasNewer true -> false on the same chat emits
        // scrollToBottomRequested once.
        const qint64 t1 = utcMs(2026, 12, 12, 10, 0);
        const qint64 t2 = utcMs(2026, 12, 12, 11, 0);
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            1, "Alex Example", false,
            {makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{10}}, false,
                              "archived hit", t1)},
            true, true, true)}});
        QTRY_VERIFY(bridge.hasNewer());
        QCOMPARE(bottomSpy.count(), 2);

        bridge.setDraftText(QStringLiteral("back to live tail"));
        bridge.sendCurrentDraft();
        QCOMPARE(bottomSpy.count(), 3);

        // Incremental same-chat update that keeps hasNewer = true does not re-emit.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            1, "Alex Example", false,
            {
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{9}}, false,
                                 "older context", t1 - 60000),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{10}}, false,
                                 "archived hit", t1),
            },
            true, true, true)}});
        QTRY_COMPARE(bridge.messages()->count(), 2);
        QVERIFY(bridge.hasNewer());
        QCOMPARE(bottomSpy.count(), 3);

        // Transitioning hasNewer true -> false on the same chat (e.g. jumpToLatest / reopen)
        // emits scrollToBottomRequested.
        bridge.jumpToLatest();
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            1, "Alex Example", false,
            {
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{9}}, false,
                                 "older context", t1 - 60000),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{10}}, false,
                                 "archived hit", t1),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{50}}, true,
                                 "back to live tail", t2),
            },
            false, false, true)}});
        QTRY_VERIFY(!bridge.hasNewer());
        QCOMPARE(bottomSpy.count(), 4);

        // Subsequent live-tail update with hasNewer staying false does not re-emit.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            1, "Alex Example", false,
            {
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{9}}, false,
                                 "older context", t1 - 60000),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{10}}, false,
                                 "archived hit", t1),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{50}}, true,
                                 "back to live tail", t2),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{51}}, false,
                                 "live reply", t2 + 60000),
            },
            false, false, true)}});
        QTRY_COMPARE(bridge.messages()->count(), 4);
        QCOMPARE(bottomSpy.count(), 4);

        // Same-chat search jump settling with hasNewer true -> false emits
        // scrollToMessageRequested, never scrollToBottomRequested.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            1, "Alex Example", false,
            {makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{10}}, false,
                              "archived hit", t1)},
            true, true, true)}});
        QTRY_VERIFY(bridge.hasNewer());
        bridge.openSearchHit(1, 50, t2, QStringLiteral("tail"));
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            1, "Alex Example", false,
            {
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{10}}, false,
                                 "archived hit", t1),
                makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{50}}, true,
                                 "back to live tail", t2),
            },
            false, false, true)}});
        QTRY_VERIFY(!bridge.hasNewer());
        QCOMPARE(messageSpy.count(), 1);
        QCOMPARE(messageSpy.at(0).at(0).toInt(), 1);
        QCOMPARE(bottomSpy.count(), 4);

        // Switching to another chat while hasNewer = true does not emit scrollToBottomRequested.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            1, "Alex Example", false,
            {makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{10}}, false,
                              "archived hit", t1)},
            true, true, true)}});
        QTRY_VERIFY(bridge.hasNewer());
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(2, "Weekend plans", true, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(2));
        QCOMPARE(bottomSpy.count(), 4);
    }

    void visibleChatRangeUpdatesPrefetchAndDedupes() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        std::vector<tapback_ffi::ChatView> manyChats;
        for (int64_t i = 1; i <= 25; ++i) {
            manyChats.push_back(
                makeChat(i, "Chat " + std::to_string(i), i == 15, false, true, 1000 + i));
        }
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{manyChats}});
        QTRY_COMPARE(prefetchPayloads(*rawPort).size(), size_t(1));
        QCOMPARE(prefetchPayloads(*rawPort)[0],
                 (std::vector<int64_t>{15, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 16}));

        // Setting visible range [10, 8) prioritizes unread chat 15 in [10, 22), then rows 10..21,
        // then fills up to 16 from top rows.
        bridge.setVisibleChatRange(10, 8);
        QCOMPARE(prefetchPayloads(*rawPort).size(), size_t(2));
        QCOMPARE(
            prefetchPayloads(*rawPort)[1],
            (std::vector<int64_t>{15, 11, 12, 13, 14, 16, 17, 18, 19, 20, 21, 22, 1, 2, 3, 4}));

        // Unchanged range does not re-emit PrefetchChats.
        bridge.setVisibleChatRange(10, 8);
        QCOMPARE(prefetchPayloads(*rawPort).size(), size_t(2));

        // Different range producing identical IDs also dedupes.
        bridge.setVisibleChatRange(10, 20);
        QCOMPARE(prefetchPayloads(*rawPort).size(), size_t(3));
        bridge.setVisibleChatRange(10, 25);
        QCOMPARE(prefetchPayloads(*rawPort).size(), size_t(3));
    }

    void activeAvatarTracksActiveAndDirectChats() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);

        QCOMPARE(bridge.activeAvatarInitials(), QString());
        QCOMPARE(bridge.activeAvatarColor(), QColor(Qt::transparent));

        QSignalSpy initialsSpy(&bridge, &SessionBridge::activeAvatarInitialsChanged);
        QSignalSpy colorSpy(&bridge, &SessionBridge::activeAvatarColorChanged);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{
            makeChat(1, "Alex Example", false, false, true, 1000),
            makeChat(2, "Weekend plans", false, true, true, 900),
        }}});
        QTRY_COMPARE(bridge.chats()->count(), 2);

        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_VERIFY(bridge.hasActiveChat());
        QCOMPARE(bridge.activeAvatarInitials(),
                 tapback::fmt::avatarInitials(QStringLiteral("Alex Example")));
        QCOMPARE(bridge.activeAvatarColor(),
                 tapback::fmt::avatarColor(QStringLiteral("iMessage;-;chat1")));
        QVERIFY(initialsSpy.count() >= 1);
        QVERIFY(colorSpy.count() >= 1);

        // Chat opened before its ChatView arrives still gets a deterministic color, then refines
        // to the guid color once Chats arrives.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(3, "Sam Example", false, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(3));
        QCOMPARE(bridge.activeAvatarInitials(), QStringLiteral("SE"));
        QCOMPARE(bridge.activeAvatarColor(),
                 tapback::fmt::avatarColor(QStringLiteral("Sam Example")));

        tapback_ffi::ChatView emptyGuidChat = makeChat(4, "Sam Example", false, false, true, 700);
        emptyGuidChat.guid.clear();
        QVERIFY(tapback::fmt::avatarColor(QString()) !=
                tapback::fmt::avatarColor(QStringLiteral("Sam Example")));

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{
            makeChat(1, "Alex Example", false, false, true, 1000),
            makeChat(2, "Weekend plans", false, true, true, 900),
            makeChat(3, "Sam Example", false, false, true, 800),
            emptyGuidChat,
        }}});
        QTRY_COMPARE(bridge.activeAvatarColor(),
                     tapback::fmt::avatarColor(QStringLiteral("iMessage;-;chat3")));

        // When a ChatView exists with an empty guid, activeAvatarColor hashes that empty guid
        // rather than activeTitle_ so it matches ChatsModel.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(4, "Sam Example", false, {})}});
        QTRY_COMPARE(bridge.activeChatId(), qint64(4));
        QCOMPARE(bridge.activeAvatarColor(), tapback::fmt::avatarColor(QString()));
        QCOMPARE(bridge.activeAvatarColor(),
                 bridge.chats()->index(3, 0).data(ChatsModel::AvatarColorRole).value<QColor>());

        // Direct conversation derives avatar from directTo.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "sam@example.com",
                .messages = {},
                .can_send = true,
            }}});
        QTRY_VERIFY(bridge.isDirect());
        QCOMPARE(bridge.activeAvatarInitials(),
                 tapback::fmt::avatarInitials(QStringLiteral("sam@example.com")));
        QCOMPARE(bridge.activeAvatarColor(),
                 tapback::fmt::avatarColor(QStringLiteral("sam@example.com")));

        // Closing conversation resets avatar to empty / transparent.
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        QTRY_VERIFY(!bridge.isDirect());
        QCOMPARE(bridge.activeAvatarInitials(), QString());
        QCOMPARE(bridge.activeAvatarColor(), QColor(Qt::transparent));

        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_VERIFY(bridge.hasActiveChat());
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{std::nullopt}});
        QTRY_VERIFY(!bridge.hasActiveChat());
        QCOMPARE(bridge.activeAvatarInitials(), QString());
        QCOMPARE(bridge.activeAvatarColor(), QColor(Qt::transparent));
    }

    void attachmentOpenedAutoClearsAndFetchingCancelsTimer() {
        {
            auto port = std::make_unique<FakeSessionPort>();
            FakeSessionPort *rawPort = port.get();
            SessionBridge bridge(
                std::move(port), false, nullptr, fixedClock, [] { return QImage(); },
                std::chrono::milliseconds(200), std::chrono::milliseconds(20));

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

            QStringList activityHistory;
            QObject::connect(&bridge, &SessionBridge::activityTextChanged, &bridge,
                             [&] { activityHistory.push_back(bridge.activityText()); });

            // Opened sets activityText, does not mark dismissible, and auto-clears after 20 ms.
            rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
                .message_id = 101,
                .index = 0,
                .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kOpened{}},
            }});
            QTRY_COMPARE(activityHistory.size(), 2);
            QCOMPARE(activityHistory.at(0), QStringLiteral("Opened menu.jpg"));
            QCOMPARE(activityHistory.at(1), QString());
            QCOMPARE(bridge.activityText(), QString());
            QVERIFY(!bridge.hasDismissibleStatus());
        }

        // Starting a new Fetching cancels the pending Opened clear timer.
        {
            auto port = std::make_unique<FakeSessionPort>();
            FakeSessionPort *rawPort = port.get();
            SessionBridge bridge(
                std::move(port), false, nullptr, fixedClock, [] { return QImage(); },
                std::chrono::milliseconds(200), std::chrono::milliseconds(80));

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

            rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
                .message_id = 101,
                .index = 0,
                .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kOpened{}},
            }});
            QTRY_COMPARE(bridge.activityText(), QStringLiteral("Opened menu.jpg"));

            rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
                .message_id = 101,
                .index = 0,
                .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{
                    .done = 0,
                    .total = 1000,
                }},
            }});
            QTRY_COMPARE(bridge.activityText(), QStringLiteral("Opening menu.jpg…"));
            QTest::qWait(120);
            QCOMPARE(bridge.activityText(), QStringLiteral("Opening menu.jpg…"));
            QVERIFY(!bridge.hasDismissibleStatus());
        }
    }

    void dismissTransientStatusAndActionsClearOnlyTransientErrors() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        QTemporaryDir tempDir;
        QVERIFY(tempDir.isValid());
        const QString photoPath = tempDir.filePath(QStringLiteral("pic.png"));
        rawPort->setInspectAttachmentHandler(
            [&](const std::string &path) -> AttachmentInspectResult {
                if (path == photoPath.toStdString()) {
                    return {tapback_ffi::StagedAttachmentInfo{
                                .path = path,
                                .name = "pic.png",
                                .bytes = 512,
                                .kind = tapback_ffi::AttachmentKind::kPhoto,
                            },
                            QString()};
                }
                return {std::nullopt, QStringLiteral("missing file")};
            });

        SessionBridge bridge(
            std::move(port), false, nullptr, fixedClock, [] { return QImage(); },
            std::chrono::milliseconds(200), std::chrono::milliseconds(20));

        QVERIFY(!bridge.hasDismissibleStatus());
        QSignalSpy dismissSpy(&bridge, &SessionBridge::hasDismissibleStatusChanged);

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(1, "Alex Example", false, {})}});
        QTRY_VERIFY(bridge.canSend());

        // 1. Local attachment staging error sets hasDismissibleStatus and is cleared by
        // dismissTransientStatus().
        QVERIFY(!bridge.stageAttachmentFile(tempDir.filePath(QStringLiteral("absent.png"))));
        QCOMPARE(bridge.activityText(), QStringLiteral("missing file"));
        QVERIFY(bridge.hasDismissibleStatus());
        QCOMPARE(dismissSpy.count(), 1);
        bridge.dismissTransientStatus();
        QCOMPARE(bridge.activityText(), QString());
        QVERIFY(!bridge.hasDismissibleStatus());
        QCOMPARE(dismissSpy.count(), 2);

        // 2. Notice::UploadFailed is dismissible and cleared by dismissTransientStatus().
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kNotice{tapback_ffi::Notice::kUploadFailed}});
        QTRY_COMPARE(bridge.noticeText(), QStringLiteral("Attachment upload failed"));
        QVERIFY(bridge.hasDismissibleStatus());
        bridge.dismissTransientStatus();
        QCOMPARE(bridge.noticeText(), QString());
        QVERIFY(!bridge.hasDismissibleStatus());

        // 3. Persistent DatabaseUnavailable and SendBlocked are NOT dismissible and stay visible,
        // while a concurrent local error can still be dismissed cleanly.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kNotice{tapback_ffi::Notice::kDatabaseUnavailable}});
        QTRY_COMPARE(bridge.noticeText(),
                     QStringLiteral("Database unreadable (Full Disk Access?)"));
        QVERIFY(!bridge.hasDismissibleStatus());
        bridge.dismissTransientStatus();
        QCOMPARE(bridge.noticeText(), QStringLiteral("Database unreadable (Full Disk Access?)"));

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kOpenChatFailed{.chat_id = 99}});
        QTRY_COMPARE(bridge.activityText(), QStringLiteral("Couldn't open chat"));
        QVERIFY(bridge.hasDismissibleStatus());
        bridge.dismissTransientStatus();
        QCOMPARE(bridge.activityText(), QString());
        QCOMPARE(bridge.noticeText(), QStringLiteral("Database unreadable (Full Disk Access?)"));
        QVERIFY(!bridge.hasDismissibleStatus());

        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kNotice{tapback_ffi::Notice::kSendBlocked}});
        QTRY_COMPARE(bridge.noticeText(), QStringLiteral("Send lane blocked; restarting the link"));
        QVERIFY(!bridge.hasDismissibleStatus());
        bridge.dismissTransientStatus();
        QCOMPARE(bridge.noticeText(), QStringLiteral("Send lane blocked; restarting the link"));

        // 4. Active Fetching is not cleared by dismissTransientStatus(), even when UploadFailed is
        // dismissed alongside it.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
            .message_id = 101,
            .index = 0,
            .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{
                .done = 0,
                .total = 1000,
            }},
        }});
        QTRY_COMPARE(bridge.activityText(), QStringLiteral("Opening attachment…"));
        QVERIFY(!bridge.hasDismissibleStatus());
        bridge.dismissTransientStatus();
        QCOMPARE(bridge.activityText(), QStringLiteral("Opening attachment…"));

        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kNotice{tapback_ffi::Notice::kUploadFailed}});
        QTRY_VERIFY(bridge.hasDismissibleStatus());
        bridge.dismissTransientStatus();
        QCOMPARE(bridge.noticeText(), QString());
        QCOMPARE(bridge.activityText(), QStringLiteral("Opening attachment…"));
        QVERIFY(!bridge.hasDismissibleStatus());

        // 5. AttachmentState::kFailed is a dismissible error.
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
            .message_id = 101,
            .index = 0,
            .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFailed{"timeout"}},
        }});
        QTRY_COMPARE(bridge.activityText(), QStringLiteral("attachment: timeout"));
        QVERIFY(bridge.hasDismissibleStatus());

        // 6. sendCurrentDraft() clears stale UploadFailed and local error without touching
        // DatabaseUnavailable.
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kNotice{tapback_ffi::Notice::kUploadFailed}});
        QTRY_COMPARE(bridge.noticeText(), QStringLiteral("Attachment upload failed"));
        bridge.setDraftText(QStringLiteral("hello"));
        bridge.sendCurrentDraft();
        QCOMPARE(bridge.noticeText(), QString());
        QCOMPARE(bridge.activityText(), QString());
        QVERIFY(!bridge.hasDismissibleStatus());

        // 7. stageAttachmentFile() clears stale UploadFailed and local error.
        QVERIFY(!bridge.stageAttachmentFile(tempDir.filePath(QStringLiteral("absent.png"))));
        QCOMPARE(bridge.activityText(), QStringLiteral("missing file"));
        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kNotice{tapback_ffi::Notice::kUploadFailed}});
        QTRY_COMPARE(bridge.noticeText(), QStringLiteral("Attachment upload failed"));
        QVERIFY(bridge.stageAttachmentFile(photoPath));
        QCOMPARE(bridge.activityText(), QString());
        QCOMPARE(bridge.noticeText(), QString());
        QVERIFY(!bridge.hasDismissibleStatus());

        // Staging also preserves DatabaseUnavailable when clearing a local error, and sending the
        // staged attachment clears UploadFailed without disturbing DatabaseUnavailable.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kNotice{tapback_ffi::Notice::kDatabaseUnavailable}});
        QTRY_COMPARE(bridge.noticeText(),
                     QStringLiteral("Database unreadable (Full Disk Access?)"));
        QVERIFY(!bridge.stageAttachmentFile(tempDir.filePath(QStringLiteral("absent.png"))));
        QVERIFY(bridge.stageAttachmentFile(photoPath));
        QCOMPARE(bridge.activityText(), QString());
        QCOMPARE(bridge.noticeText(), QStringLiteral("Database unreadable (Full Disk Access?)"));

        rawPort->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kNotice{tapback_ffi::Notice::kUploadFailed}});
        QTRY_COMPARE(bridge.noticeText(), QStringLiteral("Attachment upload failed"));
        bridge.sendCurrentDraft();
        QCOMPARE(bridge.noticeText(), QString());
        QVERIFY(!bridge.hasDismissibleStatus());
    }

    void openThreadProjectsParentAndRepliesAndUpdatesLive() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);

        QVERIFY(!bridge.threadOpen());
        QCOMPARE(bridge.threadTitle(), QString());
        QVERIFY(!bridge.threadParentMissing());
        QVERIFY(bridge.threadMessages() != nullptr);
        QCOMPARE(bridge.threadMessages()->count(), 0);

        const qint64 t0 = utcMs(2026, 12, 12, 14, 0);
        auto parent = makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{1}},
                                       false, "Parent", t0);
        parent.sender = "Alex Example";
        parent.thread_id = "M1";
        parent.thread_reply_count = 2;

        auto unrelated = makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{2}},
                                          false, "Unrelated", t0 + 10 * 1000);
        unrelated.sender = "Sam Example";

        auto reply1 = makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{3}},
                                       true, "Reply 1", t0 + 20 * 1000);
        reply1.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Parent"}};
        reply1.thread_id = "M1";
        reply1.thread_reply_count = 2;

        auto reply2 = makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{4}},
                                       false, "Reply 2", t0 + 30 * 1000);
        reply2.sender = "Alex Example";
        reply2.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Parent"}};
        reply2.thread_id = "M1";
        reply2.thread_reply_count = 2;

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(10, "Group", true, {parent, unrelated, reply1, reply2})}});
        QTRY_COMPARE(bridge.messages()->count(), 4);

        QSignalSpy threadSpy(&bridge, &SessionBridge::threadChanged);
        bridge.openThread(QStringLiteral("M1"));

        QCOMPARE(threadSpy.count(), 1);
        QVERIFY(bridge.threadOpen());
        QVERIFY(!bridge.threadParentMissing());
        QCOMPARE(bridge.threadTitle(), QStringLiteral("2 replies"));
        QCOMPARE(bridge.threadMessages()->count(), 3);
        QCOMPARE(bridge.threadMessages()->index(0, 0).data(MessagesModel::BodyTextRole).toString(),
                 QStringLiteral("Parent"));

        // Live update adds a 3rd reply.
        parent.thread_reply_count = 3;
        reply1.thread_reply_count = 3;
        reply2.thread_reply_count = 3;
        auto reply3 = makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{5}},
                                       true, "Reply 3", t0 + 40 * 1000);
        reply3.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Parent"}};
        reply3.thread_id = "M1";
        reply3.thread_reply_count = 3;

        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(10, "Group", true, {parent, unrelated, reply1, reply2, reply3})}});
        QTRY_COMPARE(bridge.threadMessages()->count(), 4);
        QCOMPARE(bridge.threadTitle(), QStringLiteral("3 replies"));
        QVERIFY(bridge.threadOpen());
        QVERIFY(!bridge.threadParentMissing());

        // Live parent unsend while replies remain keeps the thread open.
        auto unsentParent = parent;
        unsentParent.body = tapback_ffi::Body{tapback_ffi::Body::kUnsent{}};
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{makeConversation(
            10, "Group", true, {unsentParent, unrelated, reply1, reply2, reply3})}});
        QTRY_COMPARE(
            bridge.threadMessages()->index(0, 0).data(MessagesModel::BodyTextRole).toString(),
            QStringLiteral("Message unsent"));
        QVERIFY(bridge.threadOpen());
        QVERIFY(!bridge.threadParentMissing());
        QCOMPARE(bridge.threadTitle(), QStringLiteral("3 replies"));

        // Live update where all replies are unsent / gone closes the thread.
        unsentParent.thread_id = std::nullopt;
        unsentParent.thread_reply_count = 0;
        rawPort->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kConversation{
            makeConversation(10, "Group", true, {unsentParent, unrelated})}});
        QTRY_VERIFY(!bridge.threadOpen());
        QCOMPARE(bridge.threadMessages()->count(), 0);
        QCOMPARE(bridge.threadTitle(), QString());
    }

    void openThreadWithMissingParentAndCloseOnChatSwitch() {
        auto port = std::make_unique<FakeSessionPort>();
        FakeSessionPort *rawPort = port.get();
        SessionBridge bridge(std::move(port), false, nullptr, fixedClock);

        const qint64 t0 = utcMs(2026, 12, 12, 14, 0);
        auto r1 = makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{101}},
                                   false, "Reply A", t0);
        r1.sender = "Alex Example";
        r1.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kUnknown{}};
        r1.thread_id = "M404";
        r1.thread_reply_count = 2;

        auto r2 = makeTimedMessage(tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{102}},
                                   true, "Reply B", t0 + 10 * 1000);
        r2.reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kUnknown{}};
        r2.thread_id = "M404";
        r2.thread_reply_count = 2;

        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(10, "Chat 10", false, {r1, r2})}});
        QTRY_COMPARE(bridge.messages()->count(), 2);

        bridge.openThread(QStringLiteral("M404"));
        QVERIFY(bridge.threadOpen());
        QVERIFY(bridge.threadParentMissing());
        QCOMPARE(bridge.threadTitle(), QStringLiteral("2 replies"));
        QCOMPARE(bridge.threadMessages()->count(), 2);

        // Switching to another chat closes the thread.
        bridge.openChat(20);
        QVERIFY(!bridge.threadOpen());
        QCOMPARE(bridge.threadMessages()->count(), 0);
        QVERIFY(!bridge.threadParentMissing());
        QCOMPARE(bridge.threadTitle(), QString());

        // Reopen on chat 10, then startDirectChat also closes the thread.
        rawPort->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kConversation{makeConversation(10, "Chat 10", false, {r1, r2})}});
        QTRY_COMPARE(bridge.messages()->count(), 2);
        bridge.openThread(QStringLiteral("M404"));
        QVERIFY(bridge.threadOpen());

        QVERIFY(bridge.startDirectChat(QStringLiteral("+15551234567")));
        QVERIFY(!bridge.threadOpen());
        QCOMPARE(bridge.threadMessages()->count(), 0);
    }
};

TAPBACK_OFFSCREEN_TEST_MAIN(SessionBridgeTest)
#include "session_bridge_test.moc"
