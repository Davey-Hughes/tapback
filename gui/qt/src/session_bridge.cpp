#include "session_bridge.h"
#include "formatters.h"
#include "overloaded.h"
#include "window_settings.h"

#include <QBuffer>
#include <QClipboard>
#include <QGuiApplication>
#include <QIODevice>
#include <QMetaObject>
#include <QSet>

#include <algorithm>
#include <iterator>
#include <variant>

namespace {

constexpr size_t kPrefetchChatLimit = 16;
constexpr size_t kMaxSentAttachmentHistory = 64;

bool stagedAttachmentEquals(const tapback_ffi::StagedAttachmentInfo &a,
                            const tapback_ffi::StagedAttachmentInfo &b) {
    return a.path == b.path && a.name == b.name && a.bytes == b.bytes && a.kind == b.kind;
}

QString stagedAttachmentKindString(tapback_ffi::AttachmentKind kind) {
    if (kind == tapback_ffi::AttachmentKind::kPhoto) {
        return QStringLiteral("photo");
    }
    return QStringLiteral("file");
}

} // namespace

SessionBridge::SessionBridge(std::unique_ptr<SessionPort> port, bool readOnly,
                             WindowSettings *settings, Clock clock,
                             ClipboardImageReader clipboardReader,
                             std::chrono::milliseconds searchDebounce,
                             std::chrono::milliseconds activityClearDelay, QObject *parent)
    : QObject(parent), port_(std::move(port)), readOnly_(readOnly), settings_(settings),
      clock_(clock ? std::move(clock) : [] { return QDateTime::currentDateTime(); }),
      clipboardReader_(clipboardReader
                           ? std::move(clipboardReader)
                           : [] {
                                 const QClipboard *cb = QGuiApplication::clipboard();
                                 return cb ? cb->image() : QImage();
                             }),
      searchDebounce_(searchDebounce), activityClearDelay_(activityClearDelay),
      chats_(new ChatsModel(this)), messages_(new MessagesModel(this)),
      threadMessages_(new MessagesModel(this, true)), search_(new SearchModel(this)),
      newChat_(new NewChatModel(
          [this](const std::string &a, const std::string &b) {
              return port_->handlesMatch(a, b);
          },
          [this](const std::string &raw) { return port_->validateDirectHandle(raw); }, this)),
      statusText_(tapback::fmt::formatLinkStatus(
          tapback_ffi::LinkState{tapback_ffi::LinkState::kConnecting{}}, now())) {
    Q_ASSERT(port_ != nullptr);

    searchDebounceTimer_.setSingleShot(true);
    connect(&searchDebounceTimer_, &QTimer::timeout, this, &SessionBridge::submitSearchNow);

    activityClearTimer_.setSingleShot(true);
    connect(&activityClearTimer_, &QTimer::timeout, this, [this] {
        if (!closing_.load(std::memory_order_acquire) && !activityFetching_ &&
            !activityDismissible_) {
            setActivityText(QString());
            syncHasDismissibleStatus();
        }
    });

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
    searchDebounceTimer_.stop();
    activityClearTimer_.stop();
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

SearchModel *SessionBridge::search() const { return search_; }

NewChatModel *SessionBridge::newChat() const { return newChat_; }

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

QString SessionBridge::activeAvatarInitials() const { return activeAvatarInitials_; }

QColor SessionBridge::activeAvatarColor() const { return activeAvatarColor_; }

bool SessionBridge::activeIsGroup() const { return activeIsGroup_; }

bool SessionBridge::isDirect() const { return isDirect_; }

QString SessionBridge::directTo() const { return directTo_; }

bool SessionBridge::hasDismissibleStatus() const {
    return (activityDismissible_ && !activityFetching_ && !activityText_.isEmpty()) ||
           (noticeDismissible_ && !noticeText_.isEmpty());
}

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

QString SessionBridge::activeSearchQuery() const { return activeSearchQuery_; }

int SessionBridge::searchMatchCount() const { return static_cast<int>(searchMatchIds_.size()); }

int SessionBridge::currentSearchMatchIndex() const { return currentSearchMatchIndex_; }

bool SessionBridge::hasStagedAttachment() const { return activeStagedAttachment().has_value(); }

QString SessionBridge::stagedAttachmentName() const {
    const auto staged = activeStagedAttachment();
    return staged ? QString::fromStdString(staged->name) : QString();
}

QString SessionBridge::stagedAttachmentSizeText() const {
    const auto staged = activeStagedAttachment();
    return staged ? tapback::fmt::formatFileSize(staged->bytes) : QString();
}

QString SessionBridge::stagedAttachmentKind() const {
    const auto staged = activeStagedAttachment();
    return staged ? stagedAttachmentKindString(staged->kind) : QString();
}

QString SessionBridge::stagedAttachmentPath() const {
    const auto staged = activeStagedAttachment();
    return staged ? QString::fromStdString(staged->path) : QString();
}

QUrl SessionBridge::stagedAttachmentPreviewUrl() const {
    const auto staged = activeStagedAttachment();
    if (!staged || staged->kind != tapback_ffi::AttachmentKind::kPhoto) {
        return {};
    }
    return QUrl::fromLocalFile(QString::fromStdString(staged->path));
}

bool SessionBridge::threadOpen() const { return !openThreadId_.isEmpty(); }

QString SessionBridge::threadTitle() const { return threadTitle_; }

bool SessionBridge::threadParentMissing() const { return threadParentMissing_; }

MessagesModel *SessionBridge::threadMessages() const { return threadMessages_; }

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
    if (!hasActiveChat_ || isDirect_ || activeChatId_ != chatId) {
        closeThread();
    }
    pendingDirectTo_.reset();
    closingDirect_ = closingDirect_ || isDirect_;
    pendingSearchJump_.reset();
    pendingRecenter_.reset();
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kOpenChat{static_cast<int64_t>(chatId)}});
}

void SessionBridge::loadOlder() {
    if (closing_.load(std::memory_order_acquire) || !hasActiveChat_ || isDirect_ || !hasOlder_ ||
        loadingOlder_) {
        return;
    }
    pendingRecenter_.reset();
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kLoadOlder{}});
}

void SessionBridge::loadNewer() {
    if (closing_.load(std::memory_order_acquire) || !hasActiveChat_ || isDirect_ || !hasNewer_ ||
        loadingNewer_) {
        return;
    }
    pendingRecenter_.reset();
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kLoadNewer{}});
}

void SessionBridge::jumpToLatest() {
    if (closing_.load(std::memory_order_acquire) || !hasActiveChat_ || isDirect_) {
        return;
    }
    pendingSearchJump_.reset();
    pendingRecenter_.reset();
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
    if (auto stagedIt = stagedAttachments_.find(*target); stagedIt != stagedAttachments_.end()) {
        dismissTransientStatus();
        const tapback_ffi::StagedAttachmentInfo staged = std::move(stagedIt.value());
        stagedAttachments_.erase(stagedIt);
        emit stagedAttachmentChanged();

        std::optional<std::string> caption;
        if (auto draftIt = drafts_.find(*target); draftIt != drafts_.end()) {
            const QString rawCaption = std::move(draftIt.value());
            drafts_.erase(draftIt);
            emit draftTextChanged();
            if (!rawCaption.trimmed().isEmpty()) {
                caption = rawCaption.toStdString();
            }
        }

        recordPendingSentAttachment(*target, staged.name, staged.path);
        pendingRecenter_.reset();
        sendAction(tapback_ffi::Action{tapback_ffi::Action::kSendAttachment{
            .path = staged.path,
            .text = std::move(caption),
        }});
        emit scrollToBottomRequested();
        return;
    }

    const QString text = drafts_.value(*target);
    if (text.trimmed().isEmpty()) {
        return;
    }
    dismissTransientStatus();
    drafts_.remove(*target);
    emit draftTextChanged();
    pendingRecenter_.reset();
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kSendText{text.toStdString()}});
    emit scrollToBottomRequested();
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

    bool restoredAny = false;
    const QString failedText = QString::fromStdString(bodyText->v1);
    if (!failedText.trimmed().isEmpty()) {
        const QString current = drafts_.value(*target);
        const QString next =
            current.trimmed().isEmpty() ? failedText : (current + QLatin1Char('\n') + failedText);
        setDraftText(next);
        restoredAny = true;
    }

    const uint64_t localKey = static_cast<uint64_t>(localId);
    if (!msg->attachments.empty()) {
        if (auto pathIt = sentAttachmentPaths_.find(localKey);
            pathIt != sentAttachmentPaths_.end()) {
            const AttachmentInspectResult inspect = port_->inspectAttachment(pathIt->second);
            if (inspect.info.has_value()) {
                setStagedAttachment(*target, *inspect.info);
            } else {
                const QString err = inspect.error.isEmpty()
                                        ? QStringLiteral("file no longer available")
                                        : inspect.error;
                setErrorActivityText(QStringLiteral("Cannot re-attach: %1").arg(err));
            }
            restoredAny = true;
        }
    }

    if (restoredAny) {
        emit focusComposeRequested();
    }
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

void SessionBridge::setVisibleChatRange(int firstRow, int count) {
    const int clampedFirst = std::max(0, firstRow);
    const int clampedCount = std::max(0, count);
    if (clampedFirst == visibleChatFirst_ && clampedCount == visibleChatCount_) {
        return;
    }
    visibleChatFirst_ = clampedFirst;
    visibleChatCount_ = clampedCount;
    updatePrefetch();
}

void SessionBridge::dismissTransientStatus() {
    if (activityDismissible_ && !activityFetching_) {
        activityDismissible_ = false;
        setActivityText(QString());
    }
    if (noticeDismissible_) {
        noticeDismissible_ = false;
        if (activeNotice_.has_value() && *activeNotice_ == tapback_ffi::Notice::kUploadFailed) {
            activeNotice_.reset();
        }
        setNoticeText(QString());
    }
    syncHasDismissibleStatus();
}

void SessionBridge::quit() {
    searchDebounceTimer_.stop();
    activityClearTimer_.stop();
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

void SessionBridge::setSearchQuery(const QString &query) {
    if (closing_.load(std::memory_order_acquire)) {
        return;
    }
    const QString prevTrimmed = search_->query().trimmed();
    search_->setQuery(query);
    const QString nextTrimmed = query.trimmed();
    if (nextTrimmed == prevTrimmed) {
        return;
    }
    searchDebounceTimer_.stop();
    submittedSearchQuery_.reset();
    search_->clearResults();
    if (nextTrimmed.isEmpty()) {
        sendAction(tapback_ffi::Action{tapback_ffi::Action::kClearSearch{}});
        return;
    }
    searchDebounceTimer_.start(std::max(searchDebounce_, std::chrono::milliseconds::zero()));
}

void SessionBridge::submitSearchNow() {
    searchDebounceTimer_.stop();
    if (closing_.load(std::memory_order_acquire)) {
        return;
    }
    const QString trimmed = search_->query().trimmed();
    if (trimmed.isEmpty()) {
        submittedSearchQuery_.reset();
        search_->clearResults();
        return;
    }
    submittedSearchQuery_ = trimmed;
    search_->setSearching(true);
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kSearchMessages{
        .query = trimmed.toStdString(),
        .chat_id = std::nullopt,
    }});
}

void SessionBridge::cancelSearch() {
    searchDebounceTimer_.stop();
    const bool shouldClearBackend = search_->searching() || submittedSearchQuery_.has_value();
    submittedSearchQuery_.reset();
    search_->clearResults();
    search_->setQuery(QString());
    if (shouldClearBackend && !closing_.load(std::memory_order_acquire)) {
        sendAction(tapback_ffi::Action{tapback_ffi::Action::kClearSearch{}});
    }
}

void SessionBridge::openSearchRow(int row) {
    if (closing_.load(std::memory_order_acquire)) {
        return;
    }
    const std::optional<SearchModel::RowTarget> target = search_->targetAt(row);
    if (!target.has_value()) {
        return;
    }
    if (!target->isMessage) {
        cancelSearch();
        clearSearchHighlight();
        openChat(target->chatId);
        if (!readOnly_) {
            emit focusComposeRequested();
        }
        return;
    }
    const QString query = submittedSearchQuery_.value_or(search_->query().trimmed());
    openSearchHit(target->chatId, target->messageId, target->at, query);
}

void SessionBridge::openSearchHit(qint64 chatId, qint64 messageId, qint64 at,
                                  const QString &query) {
    if (closing_.load(std::memory_order_acquire)) {
        return;
    }
    const QString trimmedQuery = query.trimmed();
    pendingDirectTo_.reset();
    closingDirect_ = closingDirect_ || isDirect_;
    pendingRecenter_.reset();

    const ActiveSnapshot before = captureSnapshot();
    activeSearchQuery_ = trimmedQuery;
    pendingSearchJump_ = PendingSearchJump{
        static_cast<int64_t>(chatId),
        static_cast<int64_t>(messageId),
        static_cast<int64_t>(at),
        trimmedQuery,
    };

    const bool loadedInOpenChat = hasActiveChat_ && !isDirect_ && activeChatId_ == chatId &&
                                  messages_->rowForMessageId(messageId) >= 0;
    if (loadedInOpenChat) {
        const int targetRow = resolvePendingSearchJump(loadingNewer_, false, hasNewer_);
        emitSnapshotChanges(before);
        if (targetRow >= 0) {
            emit scrollToMessageRequested(targetRow);
        }
        return;
    }

    searchMatchIds_.clear();
    currentSearchMatchIndex_ = -1;
    messages_->setSearchHighlight({}, -1);
    emitSnapshotChanges(before);
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kOpenChatAt{
        .chat_id = static_cast<int64_t>(chatId),
        .message_id = static_cast<int64_t>(messageId),
        .at = static_cast<int64_t>(at),
    }});
}

void SessionBridge::stepSearchMatch(bool forward) {
    if (closing_.load(std::memory_order_acquire)) {
        return;
    }
    if (activeSearchQuery_.trimmed().isEmpty() || searchMatchIds_.empty()) {
        if (currentSearchMatchIndex_ != -1) {
            currentSearchMatchIndex_ = -1;
            emit searchHighlightChanged();
        }
        return;
    }
    pendingRecenter_.reset();
    const int count = static_cast<int>(searchMatchIds_.size());
    const int prevIndex = currentSearchMatchIndex_;
    int nextIndex = 0;
    if (currentSearchMatchIndex_ < 0 || currentSearchMatchIndex_ >= count) {
        nextIndex = forward ? 0 : (count - 1);
    } else if (forward) {
        nextIndex = (currentSearchMatchIndex_ + 1) % count;
    } else {
        nextIndex = (currentSearchMatchIndex_ + count - 1) % count;
    }
    currentSearchMatchIndex_ = nextIndex;
    const qint64 matchId = searchMatchIds_[static_cast<size_t>(nextIndex)];
    QSet<qint64> matchSet(searchMatchIds_.begin(), searchMatchIds_.end());
    messages_->setSearchHighlight(matchSet, matchId);
    if (currentSearchMatchIndex_ != prevIndex) {
        emit searchHighlightChanged();
    }
    const int row = messages_->rowForMessageId(matchId);
    if (row >= 0) {
        emit scrollToMessageRequested(row);
    }
}

void SessionBridge::clearSearchHighlight() {
    pendingSearchJump_.reset();
    pendingRecenter_.reset();
    if (activeSearchQuery_.isEmpty() && searchMatchIds_.empty() && currentSearchMatchIndex_ == -1) {
        return;
    }
    clearSearchHighlightState();
    emit searchHighlightChanged();
}

bool SessionBridge::startDirectChat(const QString &rawTo) {
    if (closing_.load(std::memory_order_acquire)) {
        return false;
    }
    const std::optional<std::string> validated = port_->validateDirectHandle(rawTo.toStdString());
    if (!validated.has_value()) {
        return false;
    }
    clearSearchHighlight();
    closeThread();
    closingDirect_ =
        closingDirect_ || (isDirect_ && !port_->handlesMatch(directTo_.toStdString(), *validated));
    pendingDirectTo_ = QString::fromStdString(*validated);
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kStartDirect{*validated}});
    if (!readOnly_) {
        emit focusComposeRequested();
    }
    return true;
}

void SessionBridge::closeDirectChat() {
    if (closing_.load(std::memory_order_acquire)) {
        return;
    }
    pendingDirectTo_.reset();
    closingDirect_ = true;
    sendAction(tapback_ffi::Action{tapback_ffi::Action::kCloseDirect{}});
}

bool SessionBridge::openNewChatRow(int row) {
    if (closing_.load(std::memory_order_acquire)) {
        return false;
    }
    const std::optional<NewChatModel::Target> target = newChat_->targetAt(row);
    if (!target.has_value()) {
        return false;
    }
    if (target->isDirect) {
        return startDirectChat(target->directTo);
    }
    clearSearchHighlight();
    openChat(target->chatId);
    if (!readOnly_) {
        emit focusComposeRequested();
    }
    return true;
}

bool SessionBridge::stageAttachmentFile(const QString &path) {
    if (closing_.load(std::memory_order_acquire)) {
        return false;
    }
    if (readOnly_) {
        dismissTransientStatus();
        setErrorActivityText(QStringLiteral("Read-only mode"));
        return false;
    }
    const auto target = activeComposeTarget();
    if (!target) {
        return false;
    }
    if (!computeCanSend()) {
        dismissTransientStatus();
        setErrorActivityText(linkConnected_ ? QStringLiteral("Cannot send in this chat")
                                            : QStringLiteral("Disconnected — cannot attach"));
        return false;
    }
    const AttachmentInspectResult result = port_->inspectAttachment(path.toStdString());
    if (!result.info.has_value()) {
        dismissTransientStatus();
        setErrorActivityText(result.error.isEmpty() ? QStringLiteral("Couldn't attach file")
                                                    : result.error);
        return false;
    }
    dismissTransientStatus();
    setStagedAttachment(*target, *result.info);
    emit focusComposeRequested();
    return true;
}

bool SessionBridge::stageAttachmentUrl(const QUrl &url) {
    if (closing_.load(std::memory_order_acquire)) {
        return false;
    }
    if (url.isLocalFile()) {
        return stageAttachmentFile(url.toLocalFile());
    }
    if (!url.isEmpty()) {
        dismissTransientStatus();
        setErrorActivityText(QStringLiteral("Only local files can be attached"));
    }
    return false;
}

bool SessionBridge::stageDroppedUrls(const QList<QUrl> &urls) {
    if (closing_.load(std::memory_order_acquire)) {
        return false;
    }
    for (const QUrl &url : urls) {
        if (url.isLocalFile()) {
            return stageAttachmentFile(url.toLocalFile());
        }
    }
    if (!urls.isEmpty()) {
        dismissTransientStatus();
        setErrorActivityText(QStringLiteral("Only local files can be attached"));
    }
    return false;
}

bool SessionBridge::pasteClipboardImage() {
    if (closing_.load(std::memory_order_acquire) || !computeCanSend()) {
        return false;
    }
    const auto target = activeComposeTarget();
    if (!target) {
        return false;
    }
    const QImage image = clipboardReader_ ? clipboardReader_() : QImage();
    if (image.isNull()) {
        return false;
    }
    QByteArray encoded;
    QBuffer buffer(&encoded);
    if (!buffer.open(QIODevice::WriteOnly) || !image.save(&buffer, "PNG") || encoded.isEmpty()) {
        dismissTransientStatus();
        setErrorActivityText(QStringLiteral("Couldn't encode clipboard image"));
        return true;
    }
    std::vector<uint8_t> bytes(reinterpret_cast<const uint8_t *>(encoded.constData()),
                               reinterpret_cast<const uint8_t *>(encoded.constData()) +
                                   encoded.size());
    const AttachmentInspectResult result = port_->saveClipboardImage(bytes, "png");
    if (!result.info.has_value()) {
        dismissTransientStatus();
        setErrorActivityText(result.error.isEmpty()
                                 ? QStringLiteral("Couldn't save clipboard image")
                                 : result.error);
        return true;
    }
    dismissTransientStatus();
    setStagedAttachment(*target, *result.info);
    emit focusComposeRequested();
    return true;
}

void SessionBridge::clearStagedAttachment() {
    const auto target = activeComposeTarget();
    if (!target || stagedAttachments_.remove(*target) == 0) {
        return;
    }
    emit stagedAttachmentChanged();
}

void SessionBridge::openThread(const QString &threadId) {
    if (closing_.load(std::memory_order_acquire) || threadId.isEmpty()) {
        return;
    }
    projectThread(threadId, now(), openThreadId_ != threadId);
}

void SessionBridge::closeThread() {
    if (openThreadId_.isEmpty() && threadTitle_.isEmpty() && !threadParentMissing_ &&
        threadMessages_->count() == 0) {
        return;
    }
    openThreadId_.clear();
    threadTitle_.clear();
    threadParentMissing_ = false;
    threadMessages_->setThreadMessages({}, activeIsGroup_, false, now());
    emit threadChanged();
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
            [this](const tapback_ffi::Event::kSearchResults &results) {
                handleSearchResults(results);
            },
            [this](const tapback_ffi::Event::kOpenChatFailed &failed) {
                pendingDirectTo_.reset();
                closingDirect_ = false;
                const ActiveSnapshot before = captureSnapshot();
                if (pendingSearchJump_.has_value() &&
                    pendingSearchJump_->chatId == failed.chat_id) {
                    pendingSearchJump_.reset();
                    pendingRecenter_.reset();
                    clearSearchHighlightState();
                } else if (pendingRecenter_.has_value() &&
                           pendingRecenter_->chatId == failed.chat_id) {
                    pendingRecenter_.reset();
                }
                emitSnapshotChanges(before);
                setErrorActivityText(QStringLiteral("Couldn't open chat"));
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
        noticeDismissible_ = false;
        setNoticeText(QString());
        syncHasDismissibleStatus();
    }

    emitSnapshotChanges(before);
    updatePrefetch();
}

void SessionBridge::handleChats(std::vector<tapback_ffi::ChatView> chats) {
    const ActiveSnapshot before = captureSnapshot();
    const QDateTime timestamp = now();
    chats_->setChats(std::move(chats), timestamp);
    search_->setChats(chats_->allChats(), timestamp);
    newChat_->setChats(chats_->allChats(), timestamp);
    updateActiveAvatar();
    emitSnapshotChanges(before);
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
        pendingSearchJump_.reset();
        pendingRecenter_.reset();
        clearSearchHighlightState();
        closeThread();
        messages_->setConversation(std::nullopt, now());
        updateActiveAvatar();
        emitSnapshotChanges(before);
        return;
    }

    const bool sameChat = hasActiveChat_ && !isDirect_ && activeChatId_ == conv->chat_id;
    if (!sameChat) {
        closeThread();
    }
    const bool matchesPendingJump =
        pendingSearchJump_.has_value() && pendingSearchJump_->chatId == conv->chat_id;
    if (!sameChat && !matchesPendingJump) {
        pendingSearchJump_.reset();
        pendingRecenter_.reset();
        clearSearchHighlightState();
    } else if (pendingRecenter_.has_value() && pendingRecenter_->chatId != conv->chat_id) {
        pendingRecenter_.reset();
    }

    std::optional<QString> transitionedFrom;
    if (!closingDirect_) {
        if (isDirect_) {
            transitionedFrom = directTo_;
        } else if (pendingDirectTo_.has_value()) {
            transitionedFrom = std::move(pendingDirectTo_);
        }
    }
    pendingDirectTo_.reset();
    closingDirect_ = false;
    isDirect_ = false;
    directTo_.clear();

    if (transitionedFrom.has_value()) {
        const ComposeTarget fromTarget = ComposeTarget::direct(*transitionedFrom);
        const ComposeTarget toTarget = ComposeTarget::chat(conv->chat_id);
        if (auto it = drafts_.find(fromTarget); it != drafts_.end()) {
            QString carried = std::move(it.value());
            drafts_.erase(it);
            if (!carried.isEmpty() && drafts_.value(toTarget).isEmpty()) {
                drafts_.insert(toTarget, std::move(carried));
            }
        }
        if (auto it = stagedAttachments_.find(fromTarget); it != stagedAttachments_.end()) {
            tapback_ffi::StagedAttachmentInfo carried = std::move(it.value());
            stagedAttachments_.erase(it);
            if (!stagedAttachments_.contains(toTarget)) {
                stagedAttachments_.insert(toTarget, std::move(carried));
            }
        }
        const std::string fromStd = transitionedFrom->toStdString();
        for (PendingSentAttachment &entry : pendingSentAttachments_) {
            if (entry.target.kind == ComposeTarget::Kind::Direct &&
                port_->handlesMatch(entry.target.directTo.toStdString(), fromStd)) {
                entry.target = toTarget;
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
    matchLocalSentAttachments(ComposeTarget::chat(conv->chat_id), conv->messages);
    messages_->setConversation(conv, now());
    if (!openThreadId_.isEmpty()) {
        refreshThreadModel(now());
    }

    int scrollRow = -1;
    const bool hadPendingSearchJump =
        pendingSearchJump_.has_value() && pendingSearchJump_->chatId == conv->chat_id;
    const bool hadPendingRecenter =
        pendingRecenter_.has_value() && pendingRecenter_->chatId == conv->chat_id;
    if (hadPendingSearchJump) {
        scrollRow =
            resolvePendingSearchJump(conv->loading_newer, conv->messages.empty(), conv->has_newer);
    } else {
        syncSearchHighlights();
        if (hadPendingRecenter && !conv->loading_newer) {
            const qint64 recenterMsgId = pendingRecenter_->messageId;
            pendingRecenter_.reset();
            const int recenterRow = messages_->rowForMessageId(recenterMsgId);
            if (recenterRow >= 0) {
                scrollRow = recenterRow;
            }
        }
    }

    updateActiveAvatar();
    emitSnapshotChanges(before);
    maybeMarkSeen();
    if (transitionedFrom.has_value() && !readOnly_) {
        emit focusComposeRequested();
    }
    if (scrollRow >= 0) {
        emit scrollToMessageRequested(scrollRow);
    } else if (before.hasNewer && !hasNewer_ && before.hasActiveChat && hasActiveChat_ &&
               before.activeChatId == activeChatId_ && !pendingSearchJump_.has_value() &&
               !hadPendingSearchJump && !hadPendingRecenter) {
        emit scrollToBottomRequested();
    }
}

void SessionBridge::handleDirectConversation(
    const std::optional<tapback_ffi::DirectConversationView> &direct) {
    const ActiveSnapshot before = captureSnapshot();

    if (!direct.has_value()) {
        if (!isDirect_) {
            return;
        }
        if (!hasActiveChat_ && !closingDirect_) {
            pendingDirectTo_ = directTo_;
        }
        closingDirect_ = false;
        isDirect_ = false;
        directTo_.clear();
        activeTitle_.clear();
        activeIsGroup_ = false;
        conversationCanSend_ = false;
        attachmentNames_.clear();
        closeThread();
        messages_->setDirectConversation(std::nullopt, now());
        updateActiveAvatar();
        emitSnapshotChanges(before);
        return;
    }

    pendingDirectTo_.reset();
    closingDirect_ = false;
    pendingSearchJump_.reset();
    pendingRecenter_.reset();
    clearSearchHighlightState();
    closeThread();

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
    matchLocalSentAttachments(ComposeTarget::direct(directTo_), direct->messages);
    messages_->setDirectConversation(direct, now());
    updateActiveAvatar();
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
    std::visit(tapback::overloaded{
                   [this](const tapback_ffi::AttachmentState::kFetching &) {
                       activityClearTimer_.stop();
                       activityFetching_ = true;
                       activityDismissible_ = false;
                   },
                   [this](const tapback_ffi::AttachmentState::kOpened &) {
                       activityFetching_ = false;
                       activityDismissible_ = false;
                       activityClearTimer_.start(
                           std::max(activityClearDelay_, std::chrono::milliseconds::zero()));
                   },
                   [this](const tapback_ffi::AttachmentState::kFailed &) {
                       activityClearTimer_.stop();
                       activityFetching_ = false;
                       activityDismissible_ = true;
                   },
               },
               att.state.get_variant());
    setActivityText(tapback::fmt::formatAttachmentActivity(name, att.state));
    syncHasDismissibleStatus();
}

void SessionBridge::handleSearchResults(const tapback_ffi::Event::kSearchResults &results) {
    const QString evQuery = QString::fromStdString(results.query);
    if (!submittedSearchQuery_.has_value() || *submittedSearchQuery_ != evQuery) {
        return;
    }
    const QString errorText =
        results.error.has_value() ? QString::fromStdString(*results.error) : QString();
    search_->setSearchResults(results.results, results.unsupported, errorText, now());
}

void SessionBridge::handleNotice(tapback_ffi::Notice notice) {
    activeNotice_ = notice;
    noticeDismissible_ = (notice == tapback_ffi::Notice::kUploadFailed);
    setNoticeText(tapback::fmt::formatNotice(notice));
    syncHasDismissibleStatus();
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
    std::vector<int64_t> targets =
        chats_->prefetchChatIds(visibleChatFirst_, visibleChatCount_, kPrefetchChatLimit);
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

void SessionBridge::recordPendingSentAttachment(const ComposeTarget &target,
                                                const std::string &name, const std::string &path) {
    while (pendingSentAttachments_.size() >= kMaxSentAttachmentHistory) {
        pendingSentAttachments_.pop_front();
    }
    pendingSentAttachments_.push_back(PendingSentAttachment{target, name, path});
}

void SessionBridge::matchLocalSentAttachments(
    const ComposeTarget &target, const std::vector<tapback_ffi::MessageView> &messages) {
    for (const tapback_ffi::MessageView &msg : messages) {
        const auto *local = std::get_if<tapback_ffi::MessageKey::kLocal>(&msg.key.get_variant());
        if (!local || msg.attachments.empty()) {
            continue;
        }
        if (sentAttachmentPaths_.contains(local->v1)) {
            continue;
        }
        const std::string &firstName = msg.attachments.front().name;
        const auto it = std::find_if(pendingSentAttachments_.begin(), pendingSentAttachments_.end(),
                                     [&](const PendingSentAttachment &entry) {
                                         return entry.target == target && entry.name == firstName;
                                     });
        if (it != pendingSentAttachments_.end()) {
            std::string path = std::move(it->path);
            pendingSentAttachments_.erase(it);
            if (sentAttachmentPaths_.size() >= kMaxSentAttachmentHistory &&
                !sentAttachmentPaths_.empty()) {
                sentAttachmentPaths_.erase(sentAttachmentPaths_.begin());
            }
            sentAttachmentPaths_.insert_or_assign(local->v1, std::move(path));
        }
    }
}

void SessionBridge::setStagedAttachment(const ComposeTarget &target,
                                        const tapback_ffi::StagedAttachmentInfo &info) {
    const auto it = stagedAttachments_.constFind(target);
    if (it != stagedAttachments_.constEnd() && stagedAttachmentEquals(*it, info)) {
        return;
    }
    stagedAttachments_.insert(target, info);
    if (activeComposeTarget() == target) {
        emit stagedAttachmentChanged();
    }
}

std::optional<tapback_ffi::StagedAttachmentInfo> SessionBridge::activeStagedAttachment() const {
    const auto target = activeComposeTarget();
    if (!target) {
        return std::nullopt;
    }
    const auto it = stagedAttachments_.constFind(*target);
    if (it == stagedAttachments_.constEnd()) {
        return std::nullopt;
    }
    return *it;
}

int SessionBridge::resolvePendingSearchJump(bool loadingNewer, bool isEmpty, bool hasNewer) {
    if (!pendingSearchJump_.has_value()) {
        return -1;
    }
    activeSearchQuery_ = pendingSearchJump_->query;

    const int exactRow = messages_->rowForMessageId(pendingSearchJump_->messageId);
    if (exactRow >= 0) {
        const int64_t chatId = pendingSearchJump_->chatId;
        const qint64 targetId = pendingSearchJump_->messageId;
        pendingSearchJump_.reset();
        if (loadingNewer) {
            // Keep target centered again once the newer-context load settles.
            pendingRecenter_ = PendingRecenter{chatId, targetId};
        }
        syncSearchHighlights(targetId);
        return exactRow;
    }

    if (loadingNewer) {
        syncSearchHighlights();
        return -1;
    }
    if (isEmpty) {
        if (!hasNewer) {
            pendingSearchJump_.reset();
        }
        syncSearchHighlights();
        return -1;
    }

    const int64_t jumpAt = pendingSearchJump_->at;
    pendingSearchJump_.reset();
    syncSearchHighlights();
    if (!searchMatchIds_.empty()) {
        currentSearchMatchIndex_ = 0;
        const qint64 firstId = searchMatchIds_[0];
        QSet<qint64> matchSet(searchMatchIds_.begin(), searchMatchIds_.end());
        messages_->setSearchHighlight(matchSet, firstId);
        return messages_->rowForMessageId(firstId);
    }
    if (const std::optional<qint64> closestId = messages_->closestRowIdTo(jumpAt);
        closestId.has_value()) {
        return messages_->rowForMessageId(*closestId);
    }
    return -1;
}

void SessionBridge::syncSearchHighlights(std::optional<qint64> preferredCurrentId) {
    if (activeSearchQuery_.trimmed().isEmpty()) {
        searchMatchIds_.clear();
        currentSearchMatchIndex_ = -1;
        messages_->setSearchHighlight({}, -1);
        return;
    }

    std::optional<qint64> targetId = preferredCurrentId;
    if (!targetId.has_value() && currentSearchMatchIndex_ >= 0 &&
        static_cast<size_t>(currentSearchMatchIndex_) < searchMatchIds_.size()) {
        targetId = searchMatchIds_[static_cast<size_t>(currentSearchMatchIndex_)];
    }

    searchMatchIds_ = messages_->matchingMessageIds(activeSearchQuery_);
    if (searchMatchIds_.empty()) {
        currentSearchMatchIndex_ = -1;
        messages_->setSearchHighlight({}, -1);
        return;
    }

    if (targetId.has_value()) {
        const auto it = std::find(searchMatchIds_.begin(), searchMatchIds_.end(), *targetId);
        if (it != searchMatchIds_.end()) {
            currentSearchMatchIndex_ = static_cast<int>(it - searchMatchIds_.begin());
        } else if (preferredCurrentId.has_value()) {
            currentSearchMatchIndex_ = -1;
        } else if (currentSearchMatchIndex_ >= 0) {
            currentSearchMatchIndex_ =
                std::min(currentSearchMatchIndex_, static_cast<int>(searchMatchIds_.size()) - 1);
        }
    } else {
        currentSearchMatchIndex_ = -1;
    }

    QSet<qint64> matchSet(searchMatchIds_.begin(), searchMatchIds_.end());
    const qint64 currentId = (currentSearchMatchIndex_ >= 0)
                                 ? searchMatchIds_[static_cast<size_t>(currentSearchMatchIndex_)]
                                 : -1;
    messages_->setSearchHighlight(matchSet, currentId);
}

void SessionBridge::clearSearchHighlightState() {
    activeSearchQuery_.clear();
    searchMatchIds_.clear();
    currentSearchMatchIndex_ = -1;
    messages_->setSearchHighlight({}, -1);
}

bool SessionBridge::projectThread(const QString &threadId, const QDateTime &now, bool forceEmit) {
    const std::string targetId = threadId.toStdString();
    std::optional<tapback_ffi::MessageView> parent;
    std::vector<tapback_ffi::MessageView> replies;
    for (const tapback_ffi::MessageView &msg : messages_->rawMessages()) {
        if (!msg.thread_id.has_value() || *msg.thread_id != targetId) {
            continue;
        }
        if (!msg.reply.has_value()) {
            if (!parent.has_value()) {
                parent = msg;
            }
        } else {
            replies.push_back(msg);
        }
    }
    if (replies.empty()) {
        return false;
    }

    const bool hasParent = parent.has_value();
    std::vector<tapback_ffi::MessageView> projected;
    projected.reserve((hasParent ? 1 : 0) + replies.size());
    if (hasParent) {
        projected.push_back(std::move(*parent));
    }
    projected.insert(projected.end(), std::make_move_iterator(replies.begin()),
                     std::make_move_iterator(replies.end()));

    const size_t replyCount = projected.size() - (hasParent ? 1 : 0);
    const QString nextTitle = (replyCount == 1) ? QStringLiteral("1 reply")
                                                : QStringLiteral("%1 replies").arg(replyCount);
    const bool nextMissing = !hasParent;
    const bool changed = forceEmit || openThreadId_ != threadId || threadTitle_ != nextTitle ||
                         threadParentMissing_ != nextMissing;

    openThreadId_ = threadId;
    threadTitle_ = nextTitle;
    threadParentMissing_ = nextMissing;
    threadMessages_->setThreadMessages(projected, activeIsGroup_, hasParent, now);
    if (changed) {
        emit threadChanged();
    }
    return true;
}

void SessionBridge::refreshThreadModel(const QDateTime &now) {
    if (openThreadId_.isEmpty()) {
        return;
    }
    if (!projectThread(openThreadId_, now, false)) {
        closeThread();
    }
}

SessionBridge::ActiveSnapshot SessionBridge::captureSnapshot() const {
    const auto staged = activeStagedAttachment();
    return ActiveSnapshot{
        .hasActiveChat = hasActiveChat_,
        .activeChatId = static_cast<qint64>(activeChatId_),
        .activeTitle = activeTitle_,
        .activeAvatarInitials = activeAvatarInitials_,
        .activeAvatarColor = activeAvatarColor_,
        .activeIsGroup = activeIsGroup_,
        .isDirect = isDirect_,
        .directTo = directTo_,
        .canSend = computeCanSend(),
        .hasOlder = hasOlder_,
        .loadingOlder = loadingOlder_,
        .hasNewer = hasNewer_,
        .loadingNewer = loadingNewer_,
        .draftText = draftText(),
        .hasStagedAttachment = staged.has_value(),
        .stagedAttachmentName = staged ? QString::fromStdString(staged->name) : QString(),
        .stagedAttachmentSizeText =
            staged ? tapback::fmt::formatFileSize(staged->bytes) : QString(),
        .stagedAttachmentKind = staged ? stagedAttachmentKindString(staged->kind) : QString(),
        .stagedAttachmentPath = staged ? QString::fromStdString(staged->path) : QString(),
        .activeSearchQuery = activeSearchQuery_,
        .searchMatchCount = searchMatchCount(),
        .currentSearchMatchIndex = currentSearchMatchIndex_,
    };
}

void SessionBridge::emitSnapshotChanges(const ActiveSnapshot &before) {
    const ActiveSnapshot after = captureSnapshot();
    if (after.hasActiveChat != before.hasActiveChat) {
        emit hasActiveChatChanged();
    }
    if (after.activeChatId != before.activeChatId) {
        emit activeChatIdChanged();
    }
    if (after.activeTitle != before.activeTitle) {
        emit activeTitleChanged();
    }
    if (after.activeAvatarInitials != before.activeAvatarInitials) {
        emit activeAvatarInitialsChanged();
    }
    if (after.activeAvatarColor != before.activeAvatarColor) {
        emit activeAvatarColorChanged();
    }
    if (after.activeIsGroup != before.activeIsGroup) {
        emit activeIsGroupChanged();
    }
    if (after.isDirect != before.isDirect) {
        emit isDirectChanged();
    }
    if (after.directTo != before.directTo) {
        emit directToChanged();
    }
    if (after.canSend != before.canSend) {
        emit canSendChanged();
    }
    if (after.hasOlder != before.hasOlder) {
        emit hasOlderChanged();
    }
    if (after.loadingOlder != before.loadingOlder) {
        emit loadingOlderChanged();
    }
    if (after.hasNewer != before.hasNewer) {
        emit hasNewerChanged();
    }
    if (after.loadingNewer != before.loadingNewer) {
        emit loadingNewerChanged();
    }
    if (after.draftText != before.draftText) {
        emit draftTextChanged();
    }
    if (after.hasStagedAttachment != before.hasStagedAttachment ||
        after.stagedAttachmentName != before.stagedAttachmentName ||
        after.stagedAttachmentSizeText != before.stagedAttachmentSizeText ||
        after.stagedAttachmentKind != before.stagedAttachmentKind ||
        after.stagedAttachmentPath != before.stagedAttachmentPath) {
        emit stagedAttachmentChanged();
    }
    if (after.activeSearchQuery != before.activeSearchQuery ||
        after.searchMatchCount != before.searchMatchCount ||
        after.currentSearchMatchIndex != before.currentSearchMatchIndex) {
        emit searchHighlightChanged();
    }
}

void SessionBridge::updateActiveAvatar() {
    if (isDirect_) {
        activeAvatarInitials_ = tapback::fmt::avatarInitials(directTo_);
        activeAvatarColor_ = tapback::fmt::avatarColor(directTo_);
        return;
    }
    if (!hasActiveChat_) {
        activeAvatarInitials_.clear();
        activeAvatarColor_ = QColor(Qt::transparent);
        return;
    }
    activeAvatarInitials_ = tapback::fmt::avatarInitials(activeTitle_);
    QString colorKey;
    bool foundChat = false;
    for (const tapback_ffi::ChatView &chat : chats_->allChats()) {
        if (chat.id == activeChatId_) {
            colorKey = QString::fromStdString(chat.guid);
            foundChat = true;
            break;
        }
    }
    // Match ChatsModel's guid hash when the ChatView is present, even if its guid is empty;
    // fall back to activeTitle_ only when Conversation arrives before Chats.
    activeAvatarColor_ = tapback::fmt::avatarColor(foundChat ? colorKey : activeTitle_);
}

void SessionBridge::syncHasDismissibleStatus() {
    const bool current = hasDismissibleStatus();
    if (current != lastHasDismissibleStatus_) {
        lastHasDismissibleStatus_ = current;
        emit hasDismissibleStatusChanged();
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

void SessionBridge::setErrorActivityText(const QString &text) {
    activityClearTimer_.stop();
    activityFetching_ = false;
    activityDismissible_ = !text.isEmpty();
    setActivityText(text);
    syncHasDismissibleStatus();
}

void SessionBridge::setFatalError(const QString &text) {
    if (text != fatalError_) {
        fatalError_ = text;
        emit fatalErrorChanged();
    }
}
