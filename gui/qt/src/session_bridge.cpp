#include "session_bridge.h"
#include "formatters.h"
#include "overloaded.h"
#include "window_settings.h"

#include <QMetaObject>

#include <algorithm>
#include <variant>

namespace {

constexpr size_t kPrefetchChatLimit = 10;

} // namespace

SessionBridge::SessionBridge(std::unique_ptr<SessionPort> port, bool readOnly,
                             WindowSettings *settings, Clock clock, QObject *parent)
    : QObject(parent), port_(std::move(port)), readOnly_(readOnly), settings_(settings),
      clock_(clock ? std::move(clock) : [] { return QDateTime::currentDateTime(); }),
      chats_(new ChatsModel(this)), messages_(new MessagesModel(this)),
      statusText_(tapback::fmt::formatLinkStatus(
          tapback_ffi::LinkState{tapback_ffi::LinkState::kConnecting{}}, now())) {
    Q_ASSERT(port_ != nullptr);

    if (settings_) {
        knownContactsOnly_ = settings_->knownContactsOnly();
        connect(settings_, &WindowSettings::knownContactsOnlyChanged, this, [this] {
            if (settings_) {
                setKnownContactsOnly(settings_->knownContactsOnly());
            }
        });
    }
    chats_->setKnownContactsOnly(knownContactsOnly_);
    connect(chats_, &ChatsModel::filterTextChanged, this, &SessionBridge::updatePrefetch);

    // Construct QPointer on the QObject's thread before starting the reader thread so it is never
    // created concurrently with ~QObject().
    QPointer<SessionBridge> self(this);
    readerThread_ = std::thread([this, self] { readLoop(self); });
}

SessionBridge::~SessionBridge() {
    closing_.store(true, std::memory_order_release);
    if (port_) {
        port_->close();
    }
    if (readerThread_.joinable()) {
        readerThread_.join();
    }
}

ChatsModel *SessionBridge::chats() const { return chats_; }

MessagesModel *SessionBridge::messages() const { return messages_; }

bool SessionBridge::linkConnected() const { return linkConnected_; }

bool SessionBridge::canReconnect() const { return canReconnect_; }

QString SessionBridge::statusText() const { return statusText_; }

QString SessionBridge::noticeText() const { return noticeText_; }

QString SessionBridge::activityText() const { return activityText_; }

bool SessionBridge::contactsLoading() const { return contactsLoading_; }

QString SessionBridge::fatalError() const { return fatalError_; }

bool SessionBridge::readOnly() const { return readOnly_; }

bool SessionBridge::hasActiveChat() const { return hasActiveChat_; }

qint64 SessionBridge::activeChatId() const { return activeChatId_; }

QString SessionBridge::activeTitle() const { return activeTitle_; }

bool SessionBridge::activeIsGroup() const { return activeIsGroup_; }

bool SessionBridge::isDirect() const { return isDirect_; }

QString SessionBridge::directTo() const { return directTo_; }

bool SessionBridge::canSend() const { return computeCanSend(); }

bool SessionBridge::hasOlder() const { return hasOlder_; }

bool SessionBridge::loadingOlder() const { return loadingOlder_; }

bool SessionBridge::hasNewer() const { return hasNewer_; }

bool SessionBridge::loadingNewer() const { return loadingNewer_; }

bool SessionBridge::knownContactsOnly() const { return knownContactsOnly_; }

QString SessionBridge::draftText() const {
    const auto target = activeComposeTarget();
    return target ? drafts_.value(*target) : QString();
}

bool SessionBridge::windowActive() const { return windowActive_; }

bool SessionBridge::atBottom() const { return atBottom_; }

void SessionBridge::setDraftText(const QString &text) {
    const auto target = activeComposeTarget();
    if (!target || drafts_.value(*target) == text) {
        return;
    }
    if (text.isEmpty()) {
        drafts_.remove(*target);
    } else {
        drafts_.insert(*target, text);
    }
    emit draftTextChanged();
}

void SessionBridge::setWindowActive(bool active) {
    if (active == windowActive_) {
        return;
    }
    windowActive_ = active;
    emit windowActiveChanged();
    maybeMarkSeen();
}

void SessionBridge::setAtBottom(bool atBottom) {
    if (atBottom == atBottom_) {
        return;
    }
    atBottom_ = atBottom;
    emit atBottomChanged();
    maybeMarkSeen();
}

void SessionBridge::openChat(qint64 chatId) {
    if (closing_.load(std::memory_order_acquire)) {
        return;
    }
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kOpenChat{static_cast<int64_t>(chatId)}});
}

void SessionBridge::loadOlder() {
    if (closing_.load(std::memory_order_acquire) || !hasActiveChat_ || isDirect_ || !hasOlder_ ||
        loadingOlder_) {
        return;
    }
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kLoadOlder{}});
}

void SessionBridge::loadNewer() {
    if (closing_.load(std::memory_order_acquire) || !hasActiveChat_ || isDirect_ || !hasNewer_ ||
        loadingNewer_) {
        return;
    }
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kLoadNewer{}});
}

void SessionBridge::jumpToLatest() {
    if (closing_.load(std::memory_order_acquire) || !hasActiveChat_ || isDirect_) {
        return;
    }
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kJumpToLatest{}});
}

void SessionBridge::sendCurrentDraft() {
    if (closing_.load(std::memory_order_acquire) || !computeCanSend()) {
        return;
    }
    const auto target = activeComposeTarget();
    if (!target) {
        return;
    }
    const QString text = drafts_.value(*target);
    if (text.trimmed().isEmpty()) {
        return;
    }
    drafts_.remove(*target);
    emit draftTextChanged();
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kSendText{text.toStdString()}});
}

void SessionBridge::openAttachment(qint64 messageId, int index) {
    if (closing_.load(std::memory_order_acquire) || index < 0) {
        return;
    }
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kOpenAttachment{
        static_cast<int64_t>(messageId),
        static_cast<uint64_t>(index),
    }});
}

void SessionBridge::loadPreview(qint64 messageId, int index) {
    if (closing_.load(std::memory_order_acquire) || index < 0) {
        return;
    }
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kLoadPreview{
        static_cast<int64_t>(messageId),
        static_cast<uint64_t>(index),
    }});
}

void SessionBridge::retryFailedMessage(qint64 localId) {
    if (closing_.load(std::memory_order_acquire) || readOnly_ || localId < 0) {
        return;
    }
    const auto target = activeComposeTarget();
    if (!target) {
        return;
    }
    const auto msg = messages_->messageByLocalId(static_cast<uint64_t>(localId));
    if (!msg.has_value() || !msg->send_state.has_value()) {
        return;
    }
    if (*msg->send_state != tapback_ffi::SendState::kNotSent &&
        *msg->send_state != tapback_ffi::SendState::kMaybeSent) {
        return;
    }
    const auto *bodyText = std::get_if<tapback_ffi::Body::kText>(&msg->body.get_variant());
    if (!bodyText) {
        return;
    }
    const QString failedText = QString::fromStdString(bodyText->v1);
    if (failedText.trimmed().isEmpty()) {
        return;
    }
    const QString current = drafts_.value(*target);
    const QString next =
        current.trimmed().isEmpty() ? failedText : (current + QLatin1Char('\n') + failedText);
    setDraftText(next);
    emit focusComposeRequested();
}

void SessionBridge::reconnect() {
    if (closing_.load(std::memory_order_acquire) || !canReconnect_) {
        return;
    }
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kReconnect{}});
}

void SessionBridge::setKnownContactsOnly(bool on) {
    if (on != knownContactsOnly_) {
        knownContactsOnly_ = on;
        chats_->setKnownContactsOnly(on);
        emit knownContactsOnlyChanged();
        updatePrefetch();
    }
    if (settings_ && settings_->knownContactsOnly() != on) {
        settings_->setKnownContactsOnly(on);
    }
}

void SessionBridge::quit() {
    closing_.store(true, std::memory_order_release);
    if (port_) {
        port_->close();
    }
    if (readerThread_.joinable()) {
        readerThread_.join();
    }
    if (!finishedEmitted_) {
        finishedEmitted_ = true;
        emit finished(0);
    }
}

void SessionBridge::readLoop(QPointer<SessionBridge> self) {
    while (!closing_.load(std::memory_order_acquire)) {
        std::optional<tapback_ffi::Event> event = port_->nextEvent();
        if (!event.has_value() || closing_.load(std::memory_order_acquire)) {
            break;
        }
        // Heap-move the event into a shared_ptr so Qt's queued functor never copies Event's
        // std::variant across threads (avoiding GCC -O3 -Werror=maybe-uninitialized).
        auto sharedEvent = std::make_shared<tapback_ffi::Event>(std::move(*event));
        QMetaObject::invokeMethod(
            this,
            [self, sharedEvent = std::move(sharedEvent)]() {
                if (!self || self->closing_.load(std::memory_order_acquire)) {
                    return;
                }
                self->handleEvent(std::move(*sharedEvent));
            },
            Qt::QueuedConnection);
    }
}

void SessionBridge::handleEvent(tapback_ffi::Event event) {
    std::visit(
        tapback::overloaded{
            [this](const tapback_ffi::Event::kLink &link) { handleLink(link.v1); },
            [this](const tapback_ffi::Event::kChats &chats) { handleChats(chats.v1); },
            [this](const tapback_ffi::Event::kConversation &conv) { handleConversation(conv.v1); },
            [this](const tapback_ffi::Event::kDirectConversation &direct) {
                handleDirectConversation(direct.v1);
            },
            [this](const tapback_ffi::Event::kAttachment &att) { handleAttachment(att); },
            [this](const tapback_ffi::Event::kNotice &notice) { handleNotice(notice.v1); },
            [this](const tapback_ffi::Event::kContactsLoading &loading) {
                if (loading.v1 != contactsLoading_) {
                    contactsLoading_ = loading.v1;
                    emit contactsLoadingChanged();
                }
            },
            [](const tapback_ffi::Event::kSearchResults &) {},
            [this](const tapback_ffi::Event::kOpenChatFailed &) {
                pendingDirectTo_.reset();
                setActivityText(QStringLiteral("Couldn't open chat"));
            },
            [this](const tapback_ffi::Event::kEnded &ended) { handleEnded(ended); },
        },
        event.get_variant());
}

void SessionBridge::handleLink(const tapback_ffi::LinkState &link) {
    const ActiveSnapshot before = captureSnapshot();

    const bool connected =
        std::holds_alternative<tapback_ffi::LinkState::kConnected>(link.get_variant());
    const bool canReconn =
        std::holds_alternative<tapback_ffi::LinkState::kReconnecting>(link.get_variant()) ||
        std::holds_alternative<tapback_ffi::LinkState::kFailed>(link.get_variant());

    setLinkFlags(connected, canReconn);
    setStatusText(tapback::fmt::formatLinkStatus(link, now()));

    if (connected && activeNotice_.has_value() &&
        *activeNotice_ != tapback_ffi::Notice::kContactsUnavailable) {
        activeNotice_.reset();
        setNoticeText(QString());
    }

    emitSnapshotChanges(before);
    updatePrefetch();
}

void SessionBridge::handleChats(std::vector<tapback_ffi::ChatView> chats) {
    chats_->setChats(std::move(chats), now());
    updatePrefetch();
    maybeMarkSeen();
}

void SessionBridge::handleConversation(const std::optional<tapback_ffi::ConversationView> &conv) {
    const ActiveSnapshot before = captureSnapshot();

    if (!conv.has_value()) {
        if (isDirect_) {
            return;
        }
        hasActiveChat_ = false;
        activeChatId_ = 0;
        activeTitle_.clear();
        activeIsGroup_ = false;
        hasOlder_ = false;
        loadingOlder_ = false;
        hasNewer_ = false;
        loadingNewer_ = false;
        conversationCanSend_ = false;
        attachmentNames_.clear();
        markedSeen_.reset();
        messages_->setConversation(std::nullopt, now());
        emitSnapshotChanges(before);
        return;
    }

    std::optional<QString> transitionedFrom;
    if (isDirect_) {
        transitionedFrom = directTo_;
    } else if (pendingDirectTo_.has_value()) {
        transitionedFrom = std::move(pendingDirectTo_);
    }
    pendingDirectTo_.reset();
    isDirect_ = false;
    directTo_.clear();

    if (transitionedFrom.has_value()) {
        const ComposeTarget fromTarget = ComposeTarget::direct(*transitionedFrom);
        if (auto it = drafts_.find(fromTarget); it != drafts_.end()) {
            QString carried = std::move(it.value());
            drafts_.erase(it);
            const ComposeTarget toTarget = ComposeTarget::chat(conv->chat_id);
            if (!carried.isEmpty() && drafts_.value(toTarget).isEmpty()) {
                drafts_.insert(toTarget, std::move(carried));
            }
        }
    }

    if (!hasActiveChat_ || activeChatId_ != conv->chat_id) {
        markedSeen_.reset();
    }

    hasActiveChat_ = true;
    activeChatId_ = conv->chat_id;
    activeTitle_ = QString::fromStdString(conv->title);
    activeIsGroup_ = conv->is_group;
    hasOlder_ = conv->has_older;
    loadingOlder_ = conv->loading_older;
    hasNewer_ = conv->has_newer;
    loadingNewer_ = conv->loading_newer;
    conversationCanSend_ = conv->can_send;

    recordAttachmentNames(conv->messages);
    messages_->setConversation(conv, now());
    emitSnapshotChanges(before);
    maybeMarkSeen();
}

void SessionBridge::handleDirectConversation(
    const std::optional<tapback_ffi::DirectConversationView> &direct) {
    const ActiveSnapshot before = captureSnapshot();

    if (!direct.has_value()) {
        if (!isDirect_) {
            return;
        }
        if (!hasActiveChat_) {
            pendingDirectTo_ = directTo_;
        }
        isDirect_ = false;
        directTo_.clear();
        activeTitle_.clear();
        activeIsGroup_ = false;
        conversationCanSend_ = false;
        attachmentNames_.clear();
        messages_->setDirectConversation(std::nullopt, now());
        emitSnapshotChanges(before);
        return;
    }

    pendingDirectTo_.reset();
    hasActiveChat_ = false;
    activeChatId_ = 0;
    hasOlder_ = false;
    loadingOlder_ = false;
    hasNewer_ = false;
    loadingNewer_ = false;
    markedSeen_.reset();

    isDirect_ = true;
    directTo_ = QString::fromStdString(direct->to);
    activeTitle_ = directTo_;
    activeIsGroup_ = false;
    conversationCanSend_ = direct->can_send;

    recordAttachmentNames(direct->messages);
    messages_->setDirectConversation(direct, now());
    emitSnapshotChanges(before);
}

void SessionBridge::handleAttachment(const tapback_ffi::Event::kAttachment &att) {
    const auto key = std::make_pair(att.message_id, att.index);
    QString name;
    if (auto it = attachmentNames_.find(key); it != attachmentNames_.end()) {
        name = it->second;
    } else if (lastAttachmentKey_ == key && !lastAttachmentName_.isEmpty()) {
        name = lastAttachmentName_;
    } else {
        name = QStringLiteral("attachment");
    }
    lastAttachmentKey_ = key;
    lastAttachmentName_ = name;
    setActivityText(tapback::fmt::formatAttachmentActivity(name, att.state));
}

void SessionBridge::handleNotice(tapback_ffi::Notice notice) {
    activeNotice_ = notice;
    setNoticeText(tapback::fmt::formatNotice(notice));
}

void SessionBridge::handleEnded(const tapback_ffi::Event::kEnded &ended) {
    const ActiveSnapshot before = captureSnapshot();
    setLinkFlags(false, false);
    if (ended.fatal.has_value()) {
        setStatusText(QStringLiteral("Disconnected"));
        setFatalError(QString::fromStdString(*ended.fatal));
    } else {
        setStatusText(QStringLiteral("Closed"));
    }
    emitSnapshotChanges(before);
}

void SessionBridge::sendAction(tapback_ffi::Action action) {
    if (port_) {
        port_->send(std::move(action));
    }
}

void SessionBridge::updatePrefetch() {
    if (!linkConnected_ || closing_.load(std::memory_order_acquire)) {
        return;
    }
    std::vector<int64_t> targets = chats_->topChatIds(kPrefetchChatLimit);
    if (targets == lastPrefetchIds_) {
        return;
    }
    lastPrefetchIds_ = targets;
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kPrefetchChats{std::move(targets)}});
}

void SessionBridge::maybeMarkSeen() {
    if (closing_.load(std::memory_order_acquire) || !hasActiveChat_ || isDirect_ || hasNewer_ ||
        !atBottom_ || !windowActive_) {
        return;
    }

    bool unread = false;
    std::optional<int64_t> chatLastMessageAt;
    for (const tapback_ffi::ChatView &chat : chats_->allChats()) {
        if (chat.id == activeChatId_) {
            unread = chat.unread;
            chatLastMessageAt = chat.last_message_at;
            break;
        }
    }

    if (!unread) {
        if (markedSeen_.has_value() && markedSeen_->chatId == activeChatId_) {
            markedSeen_.reset();
        }
        return;
    }

    const SeenMarker marker{activeChatId_, chatLastMessageAt};
    if (markedSeen_ == marker) {
        return;
    }
    markedSeen_ = marker;
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kSeen{activeChatId_}});
}

void SessionBridge::recordAttachmentNames(const std::vector<tapback_ffi::MessageView> &messages) {
    attachmentNames_.clear();
    for (const tapback_ffi::MessageView &msg : messages) {
        const auto *row = std::get_if<tapback_ffi::MessageKey::kRow>(&msg.key.get_variant());
        if (!row) {
            continue;
        }
        for (size_t i = 0; i < msg.attachments.size(); ++i) {
            attachmentNames_.insert_or_assign(std::make_pair(row->v1, static_cast<uint64_t>(i)),
                                              QString::fromStdString(msg.attachments[i].name));
        }
    }
}

SessionBridge::ActiveSnapshot SessionBridge::captureSnapshot() const {
    return ActiveSnapshot{
        .hasActiveChat = hasActiveChat_,
        .activeChatId = static_cast<qint64>(activeChatId_),
        .activeTitle = activeTitle_,
        .activeIsGroup = activeIsGroup_,
        .isDirect = isDirect_,
        .directTo = directTo_,
        .canSend = computeCanSend(),
        .hasOlder = hasOlder_,
        .loadingOlder = loadingOlder_,
        .hasNewer = hasNewer_,
        .loadingNewer = loadingNewer_,
        .draftText = draftText(),
    };
}

void SessionBridge::emitSnapshotChanges(const ActiveSnapshot &before) {
    if (hasActiveChat_ != before.hasActiveChat) {
        emit hasActiveChatChanged();
    }
    if (static_cast<qint64>(activeChatId_) != before.activeChatId) {
        emit activeChatIdChanged();
    }
    if (activeTitle_ != before.activeTitle) {
        emit activeTitleChanged();
    }
    if (activeIsGroup_ != before.activeIsGroup) {
        emit activeIsGroupChanged();
    }
    if (isDirect_ != before.isDirect) {
        emit isDirectChanged();
    }
    if (directTo_ != before.directTo) {
        emit directToChanged();
    }
    if (computeCanSend() != before.canSend) {
        emit canSendChanged();
    }
    if (hasOlder_ != before.hasOlder) {
        emit hasOlderChanged();
    }
    if (loadingOlder_ != before.loadingOlder) {
        emit loadingOlderChanged();
    }
    if (hasNewer_ != before.hasNewer) {
        emit hasNewerChanged();
    }
    if (loadingNewer_ != before.loadingNewer) {
        emit loadingNewerChanged();
    }
    if (draftText() != before.draftText) {
        emit draftTextChanged();
    }
}

std::optional<SessionBridge::ComposeTarget> SessionBridge::activeComposeTarget() const {
    if (isDirect_) {
        return ComposeTarget::direct(directTo_);
    }
    if (hasActiveChat_) {
        return ComposeTarget::chat(activeChatId_);
    }
    return std::nullopt;
}

bool SessionBridge::computeCanSend() const {
    return !readOnly_ && linkConnected_ && conversationCanSend_ && (hasActiveChat_ || isDirect_);
}

QDateTime SessionBridge::now() const { return clock_(); }

void SessionBridge::setLinkFlags(bool connected, bool canReconnect) {
    if (connected != linkConnected_) {
        linkConnected_ = connected;
        emit linkConnectedChanged();
    }
    if (canReconnect != canReconnect_) {
        canReconnect_ = canReconnect;
        emit canReconnectChanged();
    }
}

void SessionBridge::setStatusText(const QString &text) {
    if (text != statusText_) {
        statusText_ = text;
        emit statusTextChanged();
    }
}

void SessionBridge::setNoticeText(const QString &text) {
    if (text != noticeText_) {
        noticeText_ = text;
        emit noticeTextChanged();
    }
}

void SessionBridge::setActivityText(const QString &text) {
    if (text != activityText_) {
        activityText_ = text;
        emit activityTextChanged();
    }
}

void SessionBridge::setFatalError(const QString &text) {
    if (text != fatalError_) {
        fatalError_ = text;
        emit fatalErrorChanged();
    }
}
