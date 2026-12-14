#pragma once

#include "chats_model.h"
#include "messages_model.h"
#include "session_port.h"
#include "tapback_ffi.hpp"

#include <QDateTime>
#include <QHash>
#include <QHashFunctions>
#include <QObject>
#include <QPointer>
#include <QString>
#include <QtQml/qqmlregistration.h>

#include <atomic>
#include <cstdint>
#include <functional>
#include <map>
#include <memory>
#include <optional>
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
    Q_PROPERTY(bool activeIsGroup READ activeIsGroup NOTIFY activeIsGroupChanged)
    Q_PROPERTY(bool isDirect READ isDirect NOTIFY isDirectChanged)
    Q_PROPERTY(QString directTo READ directTo NOTIFY directToChanged)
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

public:
    using Clock = std::function<QDateTime()>;

    explicit SessionBridge(
        std::unique_ptr<SessionPort> port, bool readOnly = false,
        WindowSettings *settings = nullptr,
        Clock clock = [] { return QDateTime::currentDateTime(); }, QObject *parent = nullptr);
    ~SessionBridge() override;

    ChatsModel *chats() const;
    MessagesModel *messages() const;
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
    bool activeIsGroup() const;
    bool isDirect() const;
    QString directTo() const;
    bool canSend() const;
    bool hasOlder() const;
    bool loadingOlder() const;
    bool hasNewer() const;
    bool loadingNewer() const;
    bool knownContactsOnly() const;
    QString draftText() const;
    bool windowActive() const;
    bool atBottom() const;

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
    Q_INVOKABLE void quit();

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
    void activeIsGroupChanged();
    void isDirectChanged();
    void directToChanged();
    void canSendChanged();
    void hasOlderChanged();
    void loadingOlderChanged();
    void hasNewerChanged();
    void loadingNewerChanged();
    void knownContactsOnlyChanged();
    void draftTextChanged();
    void windowActiveChanged();
    void atBottomChanged();
    void finished(int exitCode);
    void focusComposeRequested();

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
        bool activeIsGroup = false;
        bool isDirect = false;
        QString directTo;
        bool canSend = false;
        bool hasOlder = false;
        bool loadingOlder = false;
        bool hasNewer = false;
        bool loadingNewer = false;
        QString draftText;
    };

    void readLoop(QPointer<SessionBridge> self);
    void handleEvent(tapback_ffi::Event event);
    void handleLink(const tapback_ffi::LinkState &link);
    void handleChats(std::vector<tapback_ffi::ChatView> chats);
    void handleConversation(const std::optional<tapback_ffi::ConversationView> &conv);
    void handleDirectConversation(const std::optional<tapback_ffi::DirectConversationView> &direct);
    void handleAttachment(const tapback_ffi::Event::kAttachment &att);
    void handleNotice(tapback_ffi::Notice notice);
    void handleEnded(const tapback_ffi::Event::kEnded &ended);

    void sendAction(tapback_ffi::Action action);
    void updatePrefetch();
    void maybeMarkSeen();
    void recordAttachmentNames(const std::vector<tapback_ffi::MessageView> &messages);

    ActiveSnapshot captureSnapshot() const;
    void emitSnapshotChanges(const ActiveSnapshot &before);
    std::optional<ComposeTarget> activeComposeTarget() const;
    bool computeCanSend() const;
    QDateTime now() const;

    void setLinkFlags(bool connected, bool canReconnect);
    void setStatusText(const QString &text);
    void setNoticeText(const QString &text);
    void setActivityText(const QString &text);
    void setFatalError(const QString &text);

    std::unique_ptr<SessionPort> port_;
    bool readOnly_ = false;
    QPointer<WindowSettings> settings_;
    Clock clock_;

    ChatsModel *chats_ = nullptr;
    MessagesModel *messages_ = nullptr;

    bool linkConnected_ = false;
    bool canReconnect_ = false;
    QString statusText_;
    QString noticeText_;
    std::optional<tapback_ffi::Notice> activeNotice_;
    QString activityText_;
    bool contactsLoading_ = false;
    QString fatalError_;

    bool hasActiveChat_ = false;
    int64_t activeChatId_ = 0;
    QString activeTitle_;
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
    std::optional<QString> pendingDirectTo_;
    std::vector<int64_t> lastPrefetchIds_;
    std::optional<SeenMarker> markedSeen_;
    std::map<std::pair<int64_t, uint64_t>, QString> attachmentNames_;
    std::optional<std::pair<int64_t, uint64_t>> lastAttachmentKey_;
    QString lastAttachmentName_;

    std::atomic<bool> closing_{false};
    bool finishedEmitted_ = false;
    std::thread readerThread_;
};
