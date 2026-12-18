#pragma once

#include "chats_model.h"
#include "messages_model.h"
#include "new_chat_model.h"
#include "search_model.h"
#include "session_port.h"
#include "tapback_ffi.hpp"

#include <QColor>
#include <QDateTime>
#include <QHash>
#include <QHashFunctions>
#include <QImage>
#include <QList>
#include <QObject>
#include <QPointer>
#include <QString>
#include <QTimer>
#include <QUrl>
#include <QtQml/qqmlregistration.h>

#include <atomic>
#include <chrono>
#include <cstdint>
#include <deque>
#include <functional>
#include <map>
#include <memory>
#include <optional>
#include <string>
#include <thread>
#include <utility>
#include <vector>

class WindowSettings;

class SessionBridge : public QObject {
    Q_OBJECT
    QML_ELEMENT
    QML_UNCREATABLE("main.cpp creates SessionBridge")

    Q_PROPERTY(ChatsModel *chats READ chats CONSTANT)
    Q_PROPERTY(MessagesModel *messages READ messages CONSTANT)
    Q_PROPERTY(SearchModel *search READ search CONSTANT)
    Q_PROPERTY(NewChatModel *newChat READ newChat CONSTANT)
    Q_PROPERTY(bool linkConnected READ linkConnected NOTIFY linkConnectedChanged)
    Q_PROPERTY(bool canReconnect READ canReconnect NOTIFY canReconnectChanged)
    Q_PROPERTY(QString statusText READ statusText NOTIFY statusTextChanged)
    Q_PROPERTY(QString noticeText READ noticeText NOTIFY noticeTextChanged)
    Q_PROPERTY(QString activityText READ activityText NOTIFY activityTextChanged)
    Q_PROPERTY(bool contactsLoading READ contactsLoading NOTIFY contactsLoadingChanged)
    Q_PROPERTY(QString fatalError READ fatalError NOTIFY fatalErrorChanged)
    Q_PROPERTY(bool readOnly READ readOnly CONSTANT)
    Q_PROPERTY(bool hasActiveChat READ hasActiveChat NOTIFY hasActiveChatChanged)
    Q_PROPERTY(qint64 activeChatId READ activeChatId NOTIFY activeChatIdChanged)
    Q_PROPERTY(QString activeTitle READ activeTitle NOTIFY activeTitleChanged)
    Q_PROPERTY(
        QString activeAvatarInitials READ activeAvatarInitials NOTIFY activeAvatarInitialsChanged)
    Q_PROPERTY(QColor activeAvatarColor READ activeAvatarColor NOTIFY activeAvatarColorChanged)
    Q_PROPERTY(bool activeIsGroup READ activeIsGroup NOTIFY activeIsGroupChanged)
    Q_PROPERTY(bool isDirect READ isDirect NOTIFY isDirectChanged)
    Q_PROPERTY(QString directTo READ directTo NOTIFY directToChanged)
    Q_PROPERTY(
        bool hasDismissibleStatus READ hasDismissibleStatus NOTIFY hasDismissibleStatusChanged)
    Q_PROPERTY(bool canSend READ canSend NOTIFY canSendChanged)
    Q_PROPERTY(bool hasOlder READ hasOlder NOTIFY hasOlderChanged)
    Q_PROPERTY(bool loadingOlder READ loadingOlder NOTIFY loadingOlderChanged)
    Q_PROPERTY(bool hasNewer READ hasNewer NOTIFY hasNewerChanged)
    Q_PROPERTY(bool loadingNewer READ loadingNewer NOTIFY loadingNewerChanged)
    Q_PROPERTY(bool knownContactsOnly READ knownContactsOnly WRITE setKnownContactsOnly NOTIFY
                   knownContactsOnlyChanged)
    Q_PROPERTY(QString draftText READ draftText WRITE setDraftText NOTIFY draftTextChanged)
    Q_PROPERTY(bool windowActive READ windowActive WRITE setWindowActive NOTIFY windowActiveChanged)
    Q_PROPERTY(bool atBottom READ atBottom WRITE setAtBottom NOTIFY atBottomChanged)
    Q_PROPERTY(QString activeSearchQuery READ activeSearchQuery NOTIFY searchHighlightChanged)
    Q_PROPERTY(int searchMatchCount READ searchMatchCount NOTIFY searchHighlightChanged)
    Q_PROPERTY(
        int currentSearchMatchIndex READ currentSearchMatchIndex NOTIFY searchHighlightChanged)
    Q_PROPERTY(bool hasStagedAttachment READ hasStagedAttachment NOTIFY stagedAttachmentChanged)
    Q_PROPERTY(
        QString stagedAttachmentName READ stagedAttachmentName NOTIFY stagedAttachmentChanged)
    Q_PROPERTY(QString stagedAttachmentSizeText READ stagedAttachmentSizeText NOTIFY
                   stagedAttachmentChanged)
    Q_PROPERTY(
        QString stagedAttachmentKind READ stagedAttachmentKind NOTIFY stagedAttachmentChanged)
    Q_PROPERTY(
        QString stagedAttachmentPath READ stagedAttachmentPath NOTIFY stagedAttachmentChanged)
    Q_PROPERTY(QUrl stagedAttachmentPreviewUrl READ stagedAttachmentPreviewUrl NOTIFY
                   stagedAttachmentChanged)
    Q_PROPERTY(bool threadOpen READ threadOpen NOTIFY threadChanged)
    Q_PROPERTY(QString threadTitle READ threadTitle NOTIFY threadChanged)
    Q_PROPERTY(bool threadParentMissing READ threadParentMissing NOTIFY threadChanged)
    Q_PROPERTY(MessagesModel *threadMessages READ threadMessages CONSTANT)

public:
    using Clock = std::function<QDateTime()>;
    using ClipboardImageReader = std::function<QImage()>;

    explicit SessionBridge(
        std::unique_ptr<SessionPort> port, bool readOnly = false,
        WindowSettings *settings = nullptr,
        Clock clock = [] { return QDateTime::currentDateTime(); },
        ClipboardImageReader clipboardReader = {},
        std::chrono::milliseconds searchDebounce = std::chrono::milliseconds(200),
        std::chrono::milliseconds activityClearDelay = std::chrono::milliseconds(4000),
        QObject *parent = nullptr);
    ~SessionBridge() override;

    ChatsModel *chats() const;
    MessagesModel *messages() const;
    SearchModel *search() const;
    NewChatModel *newChat() const;
    bool linkConnected() const;
    bool canReconnect() const;
    QString statusText() const;
    QString noticeText() const;
    QString activityText() const;
    bool contactsLoading() const;
    QString fatalError() const;
    bool readOnly() const;
    bool hasActiveChat() const;
    qint64 activeChatId() const;
    QString activeTitle() const;
    QString activeAvatarInitials() const;
    QColor activeAvatarColor() const;
    bool activeIsGroup() const;
    bool isDirect() const;
    QString directTo() const;
    bool hasDismissibleStatus() const;
    bool canSend() const;
    bool hasOlder() const;
    bool loadingOlder() const;
    bool hasNewer() const;
    bool loadingNewer() const;
    bool knownContactsOnly() const;
    QString draftText() const;
    bool windowActive() const;
    bool atBottom() const;
    QString activeSearchQuery() const;
    int searchMatchCount() const;
    int currentSearchMatchIndex() const;
    bool hasStagedAttachment() const;
    QString stagedAttachmentName() const;
    QString stagedAttachmentSizeText() const;
    QString stagedAttachmentKind() const;
    QString stagedAttachmentPath() const;
    QUrl stagedAttachmentPreviewUrl() const;
    bool threadOpen() const;
    QString threadTitle() const;
    bool threadParentMissing() const;
    MessagesModel *threadMessages() const;

    void setDraftText(const QString &text);
    void setWindowActive(bool active);
    void setAtBottom(bool atBottom);

    Q_INVOKABLE void openChat(qint64 chatId);
    Q_INVOKABLE void loadOlder();
    Q_INVOKABLE void loadNewer();
    Q_INVOKABLE void jumpToLatest();
    Q_INVOKABLE void sendCurrentDraft();
    Q_INVOKABLE void openAttachment(qint64 messageId, int index);
    Q_INVOKABLE void loadPreview(qint64 messageId, int index);
    Q_INVOKABLE void retryFailedMessage(qint64 localId);
    Q_INVOKABLE void reconnect();
    Q_INVOKABLE void setKnownContactsOnly(bool on);
    Q_INVOKABLE void setVisibleChatRange(int firstRow, int count);
    Q_INVOKABLE void dismissTransientStatus();
    Q_INVOKABLE void quit();
    Q_INVOKABLE void setSearchQuery(const QString &query);
    Q_INVOKABLE void submitSearchNow();
    Q_INVOKABLE void cancelSearch();
    Q_INVOKABLE void openSearchRow(int row);
    Q_INVOKABLE void openSearchHit(qint64 chatId, qint64 messageId, qint64 at,
                                   const QString &query);
    Q_INVOKABLE void stepSearchMatch(bool forward);
    Q_INVOKABLE void clearSearchHighlight();
    Q_INVOKABLE bool startDirectChat(const QString &rawTo);
    Q_INVOKABLE void closeDirectChat();
    Q_INVOKABLE bool openNewChatRow(int row);
    Q_INVOKABLE bool stageAttachmentFile(const QString &path);
    Q_INVOKABLE bool stageAttachmentUrl(const QUrl &url);
    Q_INVOKABLE bool stageDroppedUrls(const QList<QUrl> &urls);
    Q_INVOKABLE bool pasteClipboardImage();
    Q_INVOKABLE void clearStagedAttachment();
    Q_INVOKABLE void openThread(const QString &threadId);
    Q_INVOKABLE void closeThread();

signals:
    void linkConnectedChanged();
    void canReconnectChanged();
    void statusTextChanged();
    void noticeTextChanged();
    void activityTextChanged();
    void contactsLoadingChanged();
    void fatalErrorChanged();
    void hasActiveChatChanged();
    void activeChatIdChanged();
    void activeTitleChanged();
    void activeAvatarInitialsChanged();
    void activeAvatarColorChanged();
    void activeIsGroupChanged();
    void isDirectChanged();
    void directToChanged();
    void hasDismissibleStatusChanged();
    void canSendChanged();
    void hasOlderChanged();
    void loadingOlderChanged();
    void hasNewerChanged();
    void loadingNewerChanged();
    void knownContactsOnlyChanged();
    void draftTextChanged();
    void windowActiveChanged();
    void atBottomChanged();
    void searchHighlightChanged();
    void stagedAttachmentChanged();
    void scrollToMessageRequested(int row);
    void scrollToBottomRequested();
    void finished(int exitCode);
    void focusComposeRequested();
    void threadChanged();

private:
    struct ComposeTarget {
        enum class Kind {
            Chat,
            Direct,
        };

        Kind kind = Kind::Chat;
        int64_t chatId = 0;
        QString directTo;

        static ComposeTarget chat(int64_t id) { return {Kind::Chat, id, {}}; }
        static ComposeTarget direct(QString to) { return {Kind::Direct, 0, std::move(to)}; }

        bool operator==(const ComposeTarget &) const = default;

        friend size_t qHash(const ComposeTarget &key, size_t seed = 0) noexcept {
            return qHashMulti(seed, static_cast<int>(key.kind), key.chatId, key.directTo);
        }
    };

    struct SeenMarker {
        int64_t chatId = 0;
        std::optional<int64_t> lastMessageAt;

        bool operator==(const SeenMarker &) const = default;
    };

    struct ActiveSnapshot {
        bool hasActiveChat = false;
        qint64 activeChatId = 0;
        QString activeTitle;
        QString activeAvatarInitials;
        QColor activeAvatarColor{Qt::transparent};
        bool activeIsGroup = false;
        bool isDirect = false;
        QString directTo;
        bool canSend = false;
        bool hasOlder = false;
        bool loadingOlder = false;
        bool hasNewer = false;
        bool loadingNewer = false;
        QString draftText;
        bool hasStagedAttachment = false;
        QString stagedAttachmentName;
        QString stagedAttachmentSizeText;
        QString stagedAttachmentKind;
        QString stagedAttachmentPath;
        QString activeSearchQuery;
        int searchMatchCount = 0;
        int currentSearchMatchIndex = -1;
    };

    struct PendingSearchJump {
        int64_t chatId = 0;
        int64_t messageId = 0;
        int64_t at = 0;
        QString query;
    };

    struct PendingRecenter {
        int64_t chatId = 0;
        qint64 messageId = 0;
    };

    struct PendingSentAttachment {
        ComposeTarget target;
        std::string name;
        std::string path;
    };

    void readLoop(QPointer<SessionBridge> self);
    void handleEvent(tapback_ffi::Event event);
    void handleLink(const tapback_ffi::LinkState &link);
    void handleChats(std::vector<tapback_ffi::ChatView> chats);
    void handleConversation(const std::optional<tapback_ffi::ConversationView> &conv);
    void handleDirectConversation(const std::optional<tapback_ffi::DirectConversationView> &direct);
    void handleAttachment(const tapback_ffi::Event::kAttachment &att);
    void handleSearchResults(const tapback_ffi::Event::kSearchResults &results);
    void handleNotice(tapback_ffi::Notice notice);
    void handleEnded(const tapback_ffi::Event::kEnded &ended);

    void sendAction(tapback_ffi::Action action);
    void updatePrefetch();
    void maybeMarkSeen();
    void recordAttachmentNames(const std::vector<tapback_ffi::MessageView> &messages);
    void recordPendingSentAttachment(const ComposeTarget &target, const std::string &name,
                                     const std::string &path);
    void matchLocalSentAttachments(const ComposeTarget &target,
                                   const std::vector<tapback_ffi::MessageView> &messages);
    void setStagedAttachment(const ComposeTarget &target,
                             const tapback_ffi::StagedAttachmentInfo &info);
    std::optional<tapback_ffi::StagedAttachmentInfo> activeStagedAttachment() const;
    int resolvePendingSearchJump(bool loadingNewer, bool isEmpty, bool hasNewer);
    void syncSearchHighlights(std::optional<qint64> preferredCurrentId = std::nullopt);
    void clearSearchHighlightState();
    bool projectThread(const QString &threadId, const QDateTime &now, bool forceEmit = false);
    void refreshThreadModel(const QDateTime &now);

    ActiveSnapshot captureSnapshot() const;
    void emitSnapshotChanges(const ActiveSnapshot &before);
    void updateActiveAvatar();
    void syncHasDismissibleStatus();
    std::optional<ComposeTarget> activeComposeTarget() const;
    bool computeCanSend() const;
    QDateTime now() const;

    void setLinkFlags(bool connected, bool canReconnect);
    void setStatusText(const QString &text);
    void setNoticeText(const QString &text);
    void setActivityText(const QString &text);
    void setErrorActivityText(const QString &text);
    void setFatalError(const QString &text);

    std::unique_ptr<SessionPort> port_;
    bool readOnly_ = false;
    QPointer<WindowSettings> settings_;
    Clock clock_;
    ClipboardImageReader clipboardReader_;
    std::chrono::milliseconds searchDebounce_;
    std::chrono::milliseconds activityClearDelay_;

    ChatsModel *chats_ = nullptr;
    MessagesModel *messages_ = nullptr;
    MessagesModel *threadMessages_ = nullptr;
    SearchModel *search_ = nullptr;
    NewChatModel *newChat_ = nullptr;

    QString openThreadId_;
    QString threadTitle_;
    bool threadParentMissing_ = false;

    QTimer searchDebounceTimer_;
    QTimer activityClearTimer_;
    std::optional<QString> submittedSearchQuery_;
    QString activeSearchQuery_;
    std::vector<qint64> searchMatchIds_;
    int currentSearchMatchIndex_ = -1;
    std::optional<PendingSearchJump> pendingSearchJump_;
    std::optional<PendingRecenter> pendingRecenter_;

    bool linkConnected_ = false;
    bool canReconnect_ = false;
    QString statusText_;
    QString noticeText_;
    std::optional<tapback_ffi::Notice> activeNotice_;
    QString activityText_;
    bool activityFetching_ = false;
    bool activityDismissible_ = false;
    bool noticeDismissible_ = false;
    bool lastHasDismissibleStatus_ = false;
    bool contactsLoading_ = false;
    QString fatalError_;

    bool hasActiveChat_ = false;
    int64_t activeChatId_ = 0;
    QString activeTitle_;
    QString activeAvatarInitials_;
    QColor activeAvatarColor_{Qt::transparent};
    bool activeIsGroup_ = false;
    bool isDirect_ = false;
    QString directTo_;
    bool conversationCanSend_ = false;
    bool hasOlder_ = false;
    bool loadingOlder_ = false;
    bool hasNewer_ = false;
    bool loadingNewer_ = false;

    bool knownContactsOnly_ = false;
    bool windowActive_ = false;
    bool atBottom_ = false;

    QHash<ComposeTarget, QString> drafts_;
    QHash<ComposeTarget, tapback_ffi::StagedAttachmentInfo> stagedAttachments_;
    std::optional<QString> pendingDirectTo_;
    bool closingDirect_ = false;
    std::vector<int64_t> lastPrefetchIds_;
    int visibleChatFirst_ = 0;
    int visibleChatCount_ = 12;
    std::optional<SeenMarker> markedSeen_;
    std::map<std::pair<int64_t, uint64_t>, QString> attachmentNames_;
    std::optional<std::pair<int64_t, uint64_t>> lastAttachmentKey_;
    QString lastAttachmentName_;
    std::deque<PendingSentAttachment> pendingSentAttachments_;
    std::map<uint64_t, std::string> sentAttachmentPaths_;

    std::atomic<bool> closing_{false};
    bool finishedEmitted_ = false;
    std::thread readerThread_;
};
