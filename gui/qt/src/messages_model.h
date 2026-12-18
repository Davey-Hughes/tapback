#pragma once

#include "tapback_ffi.hpp"

#include <QAbstractListModel>
#include <QDate>
#include <QDateTime>
#include <QSet>
#include <QString>
#include <QVariantList>
#include <QtQml/qqmlregistration.h>

#include <cstdint>
#include <optional>
#include <vector>

class MessagesModel : public QAbstractListModel {
    Q_OBJECT
    QML_ELEMENT
    QML_UNCREATABLE("SessionBridge owns MessagesModel")

    Q_PROPERTY(int count READ count NOTIFY countChanged)

public:
    enum Role {
        MessageKeyKindRole = Qt::UserRole + 1,
        MessageIdRole,
        FromMeRole,
        SenderRole,
        ShowSenderRole,
        ShowTimeHeaderRole,
        TimeHeaderTextRole,
        IsGroupStartRole,
        IsGroupEndRole,
        BodyTextRole,
        IsUnsentRole,
        IsUnsupportedRole,
        EditedRole,
        HasReplyRole,
        ReplyTextRole,
        TimeTextRole,
        ReactionsRole,
        AttachmentsRole,
        HasSendStateRole,
        SendStateTextRole,
        CanRetryRole,
        SendFailedRole,
        DeliveryTextRole,
        DeliveryFailedRole,
        IsSearchMatchRole,
        IsCurrentSearchMatchRole,
        ThreadIdRole,
        ThreadReplyCountRole,
        IsThreadRootRole,
        ShowReplyQuoteRole,
        ShowThreadFooterRole,
        ThreadFooterTextRole,
    };
    Q_ENUM(Role)

    explicit MessagesModel(QObject *parent = nullptr, bool threadMode = false);

    int rowCount(const QModelIndex &parent = QModelIndex()) const override;
    QVariant data(const QModelIndex &index, int role = Qt::DisplayRole) const override;
    QHash<int, QByteArray> roleNames() const override;

    int count() const;

    void setThreadMode(bool threadMode);
    void setConversation(const std::optional<tapback_ffi::ConversationView> &conv,
                         const QDateTime &now);
    void setDirectConversation(const std::optional<tapback_ffi::DirectConversationView> &conv,
                               const QDateTime &now);
    void setThreadMessages(const std::vector<tapback_ffi::MessageView> &messages, bool isGroup,
                           bool hasParent, const QDateTime &now);
    void setSearchHighlight(const QSet<qint64> &matchIds, qint64 currentMatchId);

    Q_INVOKABLE int rowForMessageId(qint64 messageId) const;
    std::vector<qint64> matchingMessageIds(const QString &query) const;
    std::optional<qint64> closestRowIdTo(qint64 epochMs) const;

    const std::vector<tapback_ffi::MessageView> &rawMessages() const;
    std::optional<tapback_ffi::MessageView> messageByLocalId(uint64_t localId) const;

signals:
    void countChanged();
    void prependedRows(int addedCount);

private:
    enum class Mode {
        Empty,
        Real,
        Direct,
        Thread,
    };

    struct RowData {
        bool isLocal = false;
        qint64 messageId = 0;
        bool fromMe = false;
        QString sender;
        bool showSender = false;
        bool showTimeHeader = false;
        QString timeHeaderText;
        bool isGroupStart = false;
        bool isGroupEnd = false;
        QString bodyText;
        bool isUnsent = false;
        bool isUnsupported = false;
        bool edited = false;
        bool hasReply = false;
        QString replyText;
        QString timeText;
        QVariantList reactions;
        QVariantList attachments;
        bool hasSendState = false;
        QString sendStateText;
        bool canRetry = false;
        bool sendFailed = false;
        QString deliveryText;
        bool deliveryFailed = false;
        bool isSearchMatch = false;
        bool isCurrentSearchMatch = false;
        QString threadId;
        int threadReplyCount = 0;
        bool isThreadRoot = false;
        bool showReplyQuote = false;
        bool showThreadFooter = false;
        QString threadFooterText;

        bool operator==(const RowData &) const = default;
    };

    void clearModel();
    void applyConversation(Mode targetMode, int64_t chatId, const QString &directTo, bool isGroup,
                           const std::vector<tapback_ffi::MessageView> &messages,
                           const QDateTime &now);
    void applyMessagesUpdate(const std::vector<tapback_ffi::MessageView> &messages,
                             bool checkPrepend);
    std::vector<RowData> buildRows(const std::vector<tapback_ffi::MessageView> &messages,
                                   bool isGroup, const QDateTime &now) const;
    void emitChangedRuns(int targetOffset, int compareCount,
                         const std::vector<RowData> &previousRows, const QList<int> &roles = {});

    Mode mode_ = Mode::Empty;
    int64_t chatId_ = 0;
    QString directTo_;
    bool isGroup_ = false;
    bool threadMode_ = false;
    bool threadHasParent_ = false;
    QDateTime now_;
    std::vector<tapback_ffi::MessageView> messages_;
    std::vector<RowData> rows_;
    QSet<qint64> matchIds_;
    qint64 currentMatchId_ = -1;
};
