#include "messages_model.h"
#include "formatters.h"
#include "overloaded.h"

#include <QTimeZone>
#include <QUrl>
#include <QVariantMap>

#include <algorithm>
#include <cstddef>
#include <iterator>
#include <limits>
#include <utility>
#include <variant>

namespace {

constexpr qint64 kGroupGapMs = 5 * 60 * 1000;
constexpr qint64 kTimeHeaderGapMs = 15 * 60 * 1000;

std::pair<bool, qint64> keyParts(const tapback_ffi::MessageKey &key) {
    return std::visit(tapback::overloaded{
                          [](const tapback_ffi::MessageKey::kRow &row) {
                              return std::pair<bool, qint64>{false, static_cast<qint64>(row.v1)};
                          },
                          [](const tapback_ffi::MessageKey::kLocal &local) {
                              return std::pair<bool, qint64>{true, static_cast<qint64>(local.v1)};
                          },
                      },
                      key.get_variant());
}

bool keysEqual(const tapback_ffi::MessageKey &a, const tapback_ffi::MessageKey &b) {
    return keyParts(a) == keyParts(b);
}

QString collapseControlChars(const std::string &text) {
    QString out = QString::fromStdString(text);
    for (QChar &ch : out) {
        if (ch.category() == QChar::Other_Control) {
            ch = QLatin1Char(' ');
        }
    }
    return out;
}

QString attachmentKindString(tapback_ffi::AttachmentKind kind) {
    switch (kind) {
    case tapback_ffi::AttachmentKind::kPhoto:
        return QStringLiteral("photo");
    case tapback_ffi::AttachmentKind::kFile:
        return QStringLiteral("file");
    case tapback_ffi::AttachmentKind::kMissing:
        return QStringLiteral("missing");
    }
    Q_UNREACHABLE();
}

QVariantList buildReactions(const std::vector<tapback_ffi::ReactionCount> &reactions) {
    QVariantList list;
    list.reserve(static_cast<qsizetype>(reactions.size()));
    for (const tapback_ffi::ReactionCount &reaction : reactions) {
        QVariantMap item;
        item.insert(QStringLiteral("label"), tapback::fmt::formatReactionLabel(reaction));
        item.insert(QStringLiteral("mine"), reaction.mine);
        list.push_back(item);
    }
    return list;
}

QVariantList buildAttachments(const std::vector<tapback_ffi::AttachmentView> &attachments) {
    QVariantList list;
    list.reserve(static_cast<qsizetype>(attachments.size()));
    for (size_t i = 0; i < attachments.size(); ++i) {
        const tapback_ffi::AttachmentView &att = attachments[i];
        QString previewState;
        QUrl previewUrl;
        QString previewError;
        std::visit(tapback::overloaded{
                       [&](const tapback_ffi::PreviewState::kNone &) {
                           previewState = QStringLiteral("none");
                       },
                       [&](const tapback_ffi::PreviewState::kLoading &) {
                           previewState = QStringLiteral("loading");
                       },
                       [&](const tapback_ffi::PreviewState::kReady &ready) {
                           previewState = QStringLiteral("ready");
                           previewUrl = QUrl::fromLocalFile(QString::fromStdString(ready.v1));
                       },
                       [&](const tapback_ffi::PreviewState::kFailed &failed) {
                           previewState = QStringLiteral("failed");
                           previewError = QString::fromStdString(failed.v1);
                       },
                   },
                   att.preview.get_variant());

        QVariantMap item;
        item.insert(QStringLiteral("index"), static_cast<int>(i));
        item.insert(QStringLiteral("kind"), attachmentKindString(att.kind));
        item.insert(QStringLiteral("name"), QString::fromStdString(att.name));
        item.insert(QStringLiteral("sizeText"), tapback::fmt::formatFileSize(att.bytes));
        item.insert(QStringLiteral("previewState"), previewState);
        item.insert(QStringLiteral("previewUrl"), previewUrl);
        item.insert(QStringLiteral("previewError"), previewError);
        list.push_back(item);
    }
    return list;
}

} // namespace

MessagesModel::MessagesModel(QObject *parent, bool threadMode)
    : QAbstractListModel(parent), threadMode_(threadMode), now_(QDateTime::currentDateTime()) {}

int MessagesModel::rowCount(const QModelIndex &parent) const {
    if (parent.isValid()) {
        return 0;
    }
    return static_cast<int>(rows_.size());
}

QVariant MessagesModel::data(const QModelIndex &index, int role) const {
    if (!index.isValid() || index.row() < 0 || index.row() >= static_cast<int>(rows_.size())) {
        return {};
    }
    const RowData &row = rows_[static_cast<size_t>(index.row())];
    switch (role) {
    case MessageKeyKindRole:
        return row.isLocal;
    case MessageIdRole:
        return row.messageId;
    case FromMeRole:
        return row.fromMe;
    case SenderRole:
        return row.sender;
    case ShowSenderRole:
        return row.showSender;
    case ShowTimeHeaderRole:
        return row.showTimeHeader;
    case TimeHeaderTextRole:
        return row.timeHeaderText;
    case IsGroupStartRole:
        return row.isGroupStart;
    case IsGroupEndRole:
        return row.isGroupEnd;
    case Qt::DisplayRole:
    case BodyTextRole:
        return row.bodyText;
    case IsUnsentRole:
        return row.isUnsent;
    case IsUnsupportedRole:
        return row.isUnsupported;
    case EditedRole:
        return row.edited;
    case HasReplyRole:
        return row.hasReply;
    case ReplyTextRole:
        return row.replyText;
    case TimeTextRole:
        return row.timeText;
    case ReactionsRole:
        return row.reactions;
    case AttachmentsRole:
        return row.attachments;
    case HasSendStateRole:
        return row.hasSendState;
    case SendStateTextRole:
        return row.sendStateText;
    case CanRetryRole:
        return row.canRetry;
    case SendFailedRole:
        return row.sendFailed;
    case DeliveryTextRole:
        return row.deliveryText;
    case DeliveryFailedRole:
        return row.deliveryFailed;
    case IsSearchMatchRole:
        return row.isSearchMatch;
    case IsCurrentSearchMatchRole:
        return row.isCurrentSearchMatch;
    case ThreadIdRole:
        return row.threadId;
    case ThreadReplyCountRole:
        return row.threadReplyCount;
    case IsThreadRootRole:
        return row.isThreadRoot;
    case ShowReplyQuoteRole:
        return row.showReplyQuote;
    case ShowThreadFooterRole:
        return row.showThreadFooter;
    case ThreadFooterTextRole:
        return row.threadFooterText;
    default:
        return {};
    }
}

QHash<int, QByteArray> MessagesModel::roleNames() const {
    return {
        {MessageKeyKindRole, QByteArrayLiteral("isLocal")},
        {MessageIdRole, QByteArrayLiteral("messageId")},
        {FromMeRole, QByteArrayLiteral("fromMe")},
        {SenderRole, QByteArrayLiteral("sender")},
        {ShowSenderRole, QByteArrayLiteral("showSender")},
        {ShowTimeHeaderRole, QByteArrayLiteral("showTimeHeader")},
        {TimeHeaderTextRole, QByteArrayLiteral("timeHeaderText")},
        {IsGroupStartRole, QByteArrayLiteral("isGroupStart")},
        {IsGroupEndRole, QByteArrayLiteral("isGroupEnd")},
        {BodyTextRole, QByteArrayLiteral("bodyText")},
        {IsUnsentRole, QByteArrayLiteral("isUnsent")},
        {IsUnsupportedRole, QByteArrayLiteral("isUnsupported")},
        {EditedRole, QByteArrayLiteral("edited")},
        {HasReplyRole, QByteArrayLiteral("hasReply")},
        {ReplyTextRole, QByteArrayLiteral("replyText")},
        {TimeTextRole, QByteArrayLiteral("timeText")},
        {ReactionsRole, QByteArrayLiteral("reactions")},
        {AttachmentsRole, QByteArrayLiteral("attachments")},
        {HasSendStateRole, QByteArrayLiteral("hasSendState")},
        {SendStateTextRole, QByteArrayLiteral("sendStateText")},
        {CanRetryRole, QByteArrayLiteral("canRetry")},
        {SendFailedRole, QByteArrayLiteral("sendFailed")},
        {DeliveryTextRole, QByteArrayLiteral("deliveryText")},
        {DeliveryFailedRole, QByteArrayLiteral("deliveryFailed")},
        {IsSearchMatchRole, QByteArrayLiteral("isSearchMatch")},
        {IsCurrentSearchMatchRole, QByteArrayLiteral("isCurrentSearchMatch")},
        {ThreadIdRole, QByteArrayLiteral("threadId")},
        {ThreadReplyCountRole, QByteArrayLiteral("threadReplyCount")},
        {IsThreadRootRole, QByteArrayLiteral("isThreadRoot")},
        {ShowReplyQuoteRole, QByteArrayLiteral("showReplyQuote")},
        {ShowThreadFooterRole, QByteArrayLiteral("showThreadFooter")},
        {ThreadFooterTextRole, QByteArrayLiteral("threadFooterText")},
    };
}

int MessagesModel::count() const { return static_cast<int>(rows_.size()); }

void MessagesModel::setThreadMode(bool threadMode) {
    if (threadMode_ == threadMode) {
        return;
    }
    threadMode_ = threadMode;
    if (messages_.empty()) {
        return;
    }
    std::vector<RowData> previousRows = std::move(rows_);
    rows_ = buildRows(messages_, isGroup_, now_);
    emitChangedRuns(0, count(), previousRows);
}

void MessagesModel::setConversation(const std::optional<tapback_ffi::ConversationView> &conv,
                                    const QDateTime &now) {
    if (!conv.has_value()) {
        clearModel();
        return;
    }
    applyConversation(Mode::Real, conv->chat_id, QString(), conv->is_group, conv->messages, now);
}

void MessagesModel::setDirectConversation(
    const std::optional<tapback_ffi::DirectConversationView> &conv, const QDateTime &now) {
    if (!conv.has_value()) {
        clearModel();
        return;
    }
    applyConversation(Mode::Direct, 0, QString::fromStdString(conv->to), false, conv->messages,
                      now);
}

void MessagesModel::setThreadMessages(const std::vector<tapback_ffi::MessageView> &messages,
                                      bool isGroup, bool hasParent, const QDateTime &now) {
    if (messages.empty()) {
        clearModel();
        return;
    }
    const bool sameThreadShape =
        mode_ == Mode::Thread && isGroup_ == isGroup && threadHasParent_ == hasParent;
    if (!sameThreadShape) {
        const int oldCount = count();
        beginResetModel();
        mode_ = Mode::Thread;
        chatId_ = 0;
        directTo_.clear();
        isGroup_ = isGroup;
        threadHasParent_ = hasParent;
        now_ = now;
        messages_ = messages;
        rows_ = buildRows(messages_, isGroup_, now_);
        endResetModel();
        if (count() != oldCount) {
            emit countChanged();
        }
        return;
    }
    now_ = now;
    applyMessagesUpdate(messages, false);
}

void MessagesModel::setSearchHighlight(const QSet<qint64> &matchIds, qint64 currentMatchId) {
    matchIds_ = matchIds;
    currentMatchId_ = currentMatchId;
    if (rows_.empty()) {
        return;
    }
    std::vector<RowData> previousRows = rows_;
    for (RowData &row : rows_) {
        row.isSearchMatch = !row.isLocal && matchIds_.contains(row.messageId);
        row.isCurrentSearchMatch = row.isSearchMatch && row.messageId == currentMatchId_;
    }
    emitChangedRuns(0, count(), previousRows, {IsSearchMatchRole, IsCurrentSearchMatchRole});
}

int MessagesModel::rowForMessageId(qint64 messageId) const {
    for (size_t i = 0; i < rows_.size(); ++i) {
        if (!rows_[i].isLocal && rows_[i].messageId == messageId) {
            return static_cast<int>(i);
        }
    }
    return -1;
}

std::vector<qint64> MessagesModel::matchingMessageIds(const QString &query) const {
    const QString needle = query.trimmed();
    if (needle.isEmpty()) {
        return {};
    }
    std::vector<qint64> matches;
    for (const tapback_ffi::MessageView &msg : messages_) {
        const auto *rowKey = std::get_if<tapback_ffi::MessageKey::kRow>(&msg.key.get_variant());
        if (rowKey == nullptr) {
            continue;
        }
        const auto *textBody = std::get_if<tapback_ffi::Body::kText>(&msg.body.get_variant());
        if (textBody == nullptr) {
            continue;
        }
        if (QString::fromStdString(textBody->v1).contains(needle, Qt::CaseInsensitive)) {
            matches.push_back(rowKey->v1);
            continue;
        }
        if (isGroup_ && !msg.from_me && msg.sender.has_value() &&
            QString::fromStdString(*msg.sender).contains(needle, Qt::CaseInsensitive)) {
            matches.push_back(rowKey->v1);
            continue;
        }
        if (msg.reply.has_value()) {
            if (const auto *quote =
                    std::get_if<tapback_ffi::ReplyView::kQuote>(&msg.reply->get_variant());
                quote != nullptr &&
                QString::fromStdString(quote->v1).contains(needle, Qt::CaseInsensitive)) {
                matches.push_back(rowKey->v1);
                continue;
            }
        }
        const bool attachmentMatch = std::any_of(
            msg.attachments.begin(), msg.attachments.end(),
            [&needle](const tapback_ffi::AttachmentView &att) {
                return QString::fromStdString(att.name).contains(needle, Qt::CaseInsensitive);
            });
        if (attachmentMatch) {
            matches.push_back(rowKey->v1);
        }
    }
    return matches;
}

std::optional<qint64> MessagesModel::closestRowIdTo(qint64 epochMs) const {
    std::optional<qint64> bestId;
    uint64_t bestDist = 0;
    for (const tapback_ffi::MessageView &msg : messages_) {
        const auto *rowKey = std::get_if<tapback_ffi::MessageKey::kRow>(&msg.key.get_variant());
        if (rowKey == nullptr) {
            continue;
        }
        const uint64_t dist =
            (msg.at >= epochMs) ? (static_cast<uint64_t>(msg.at) - static_cast<uint64_t>(epochMs))
                                : (static_cast<uint64_t>(epochMs) - static_cast<uint64_t>(msg.at));
        if (!bestId.has_value() || dist < bestDist) {
            bestDist = dist;
            bestId = static_cast<qint64>(rowKey->v1);
        }
    }
    return bestId;
}

const std::vector<tapback_ffi::MessageView> &MessagesModel::rawMessages() const {
    return messages_;
}

std::optional<tapback_ffi::MessageView> MessagesModel::messageByLocalId(uint64_t localId) const {
    for (const tapback_ffi::MessageView &msg : messages_) {
        if (const auto *local =
                std::get_if<tapback_ffi::MessageKey::kLocal>(&msg.key.get_variant());
            local != nullptr && local->v1 == localId) {
            return msg;
        }
    }
    return std::nullopt;
}

void MessagesModel::clearModel() {
    if (mode_ == Mode::Empty && rows_.empty()) {
        return;
    }
    const int oldCount = count();
    beginResetModel();
    mode_ = Mode::Empty;
    chatId_ = 0;
    directTo_.clear();
    isGroup_ = false;
    threadHasParent_ = false;
    messages_.clear();
    rows_.clear();
    endResetModel();
    if (oldCount != 0) {
        emit countChanged();
    }
}

void MessagesModel::applyConversation(Mode targetMode, int64_t chatId, const QString &directTo,
                                      bool isGroup,
                                      const std::vector<tapback_ffi::MessageView> &messages,
                                      const QDateTime &now) {
    const bool sameConversation = mode_ == targetMode && isGroup_ == isGroup &&
                                  ((targetMode == Mode::Real && chatId_ == chatId) ||
                                   (targetMode == Mode::Direct && directTo_ == directTo));

    if (!sameConversation) {
        const int oldCount = count();
        beginResetModel();
        mode_ = targetMode;
        chatId_ = chatId;
        directTo_ = directTo;
        isGroup_ = isGroup;
        threadHasParent_ = false;
        now_ = now;
        messages_ = messages;
        rows_ = buildRows(messages_, isGroup_, now_);
        endResetModel();
        if (count() != oldCount) {
            emit countChanged();
        }
        return;
    }

    now_ = now;
    applyMessagesUpdate(messages, true);
}

void MessagesModel::applyMessagesUpdate(const std::vector<tapback_ffi::MessageView> &messages,
                                        bool checkPrepend) {
    const size_t oldSize = messages_.size();
    const size_t newSize = messages.size();

    if (oldSize == 0 && newSize == 0) {
        return;
    }

    if (oldSize == 0 && newSize > 0) {
        beginInsertRows(QModelIndex(), 0, static_cast<int>(newSize) - 1);
        messages_ = messages;
        rows_ = buildRows(messages_, isGroup_, now_);
        endInsertRows();
        emit countChanged();
        return;
    }

    // Check LoadOlder prepend first so prepending older pages always emits prependedRows.
    if (checkPrepend && oldSize > 0 && newSize > oldSize) {
        const size_t prependCount = newSize - oldSize;
        bool matchesSuffix = true;
        for (size_t i = 0; i < oldSize; ++i) {
            if (!keysEqual(messages_[i].key, messages[prependCount + i].key)) {
                matchesSuffix = false;
                break;
            }
        }
        if (matchesSuffix) {
            std::vector<RowData> newRows = buildRows(messages, isGroup_, now_);
            beginInsertRows(QModelIndex(), 0, static_cast<int>(prependCount) - 1);
            std::vector<RowData> previousRows = std::move(rows_);
            messages_ = messages;
            rows_ = std::move(newRows);
            endInsertRows();
            emitChangedRuns(static_cast<int>(prependCount), static_cast<int>(oldSize),
                            previousRows);
            emit countChanged();
            emit prependedRows(static_cast<int>(prependCount));
            return;
        }
    }

    const size_t minSize = std::min(oldSize, newSize);
    size_t prefixLen = 0;
    while (prefixLen < minSize && keysEqual(messages_[prefixLen].key, messages[prefixLen].key)) {
        ++prefixLen;
    }

    // Preserve the leading unchanged-key prefix so tail appends and Local -> Row settlements do not
    // reset existing delegates or scroll position.
    if (prefixLen > 0) {
        const int oldCount = count();
        std::vector<RowData> newRows = buildRows(messages, isGroup_, now_);

        if (oldSize > prefixLen) {
            beginRemoveRows(QModelIndex(), static_cast<int>(prefixLen),
                            static_cast<int>(oldSize) - 1);
            rows_.erase(rows_.begin() + static_cast<std::ptrdiff_t>(prefixLen), rows_.end());
            messages_.erase(messages_.begin() + static_cast<std::ptrdiff_t>(prefixLen),
                            messages_.end());
            endRemoveRows();
        }

        if (newSize > prefixLen) {
            beginInsertRows(QModelIndex(), static_cast<int>(prefixLen),
                            static_cast<int>(newSize) - 1);
            rows_.insert(
                rows_.end(),
                std::make_move_iterator(newRows.begin() + static_cast<std::ptrdiff_t>(prefixLen)),
                std::make_move_iterator(newRows.end()));
            messages_.insert(messages_.end(),
                             messages.begin() + static_cast<std::ptrdiff_t>(prefixLen),
                             messages.end());
            endInsertRows();
        }

        std::vector<RowData> previousPrefixRows;
        previousPrefixRows.reserve(prefixLen);
        for (size_t i = 0; i < prefixLen; ++i) {
            previousPrefixRows.push_back(std::move(rows_[i]));
            rows_[i] = std::move(newRows[i]);
        }
        messages_ = messages;
        emitChangedRuns(0, static_cast<int>(prefixLen), previousPrefixRows);
        if (count() != oldCount) {
            emit countChanged();
        }
        return;
    }

    // History diverged or cleared on the same chat.
    const int oldCount = count();
    beginResetModel();
    messages_ = messages;
    rows_ = buildRows(messages_, isGroup_, now_);
    endResetModel();
    if (count() != oldCount) {
        emit countChanged();
    }
}

std::vector<MessagesModel::RowData>
MessagesModel::buildRows(const std::vector<tapback_ffi::MessageView> &messages, bool isGroup,
                         const QDateTime &now) const {
    std::vector<RowData> result;
    result.reserve(messages.size());
    std::vector<QDate> localDates;
    localDates.reserve(messages.size());

    for (size_t i = 0; i < messages.size(); ++i) {
        const tapback_ffi::MessageView &msg = messages[i];
        const auto [isLocal, messageId] = keyParts(msg.key);

        const QDate localDate = QDateTime::fromMSecsSinceEpoch(msg.at, now.timeZone()).date();
        localDates.push_back(localDate);
        const bool dateChanged = (i == 0) || (localDate != localDates[i - 1]);
        const bool showTimeHeader =
            dateChanged || (i > 0 && msg.at - messages[i - 1].at >= kTimeHeaderGapMs);
        const QString timeHeaderText =
            showTimeHeader ? tapback::fmt::formatTimeHeader(msg.at, dateChanged, now) : QString();

        const QString sender =
            msg.sender.has_value() ? QString::fromStdString(*msg.sender) : QString();

        QString bodyText;
        bool isUnsent = false;
        bool isUnsupported = false;
        std::visit(tapback::overloaded{
                       [&](const tapback_ffi::Body::kText &text) {
                           bodyText = QString::fromStdString(text.v1);
                       },
                       [&](const tapback_ffi::Body::kUnsent &) {
                           isUnsent = true;
                           bodyText = QStringLiteral("Message unsent");
                       },
                       [&](const tapback_ffi::Body::kUnsupported &) {
                           isUnsupported = true;
                           bodyText = QStringLiteral("[message tapback can't show]");
                       },
                   },
                   msg.body.get_variant());

        // Unsending withdraws edits, replies, reactions, and attachments from display.
        const bool edited = !isUnsent && !isUnsupported && msg.edited;
        const bool hasReply = !isUnsent && msg.reply.has_value();
        QString replyText;
        if (hasReply) {
            replyText = std::visit(tapback::overloaded{
                                       [](const tapback_ffi::ReplyView::kQuote &quote) {
                                           return collapseControlChars(quote.v1);
                                       },
                                       [](const tapback_ffi::ReplyView::kUnknown &) {
                                           return QStringLiteral("Replying to earlier message");
                                       },
                                   },
                                   msg.reply->get_variant());
        }

        const bool hasSendState = msg.send_state.has_value();
        const QString sendStateText =
            hasSendState ? tapback::fmt::formatSendState(*msg.send_state) : QString();
        const bool canRetry =
            hasSendState && (*msg.send_state == tapback_ffi::SendState::kNotSent ||
                             *msg.send_state == tapback_ffi::SendState::kMaybeSent);
        const bool sendFailed =
            hasSendState && (*msg.send_state == tapback_ffi::SendState::kNotSent);

        const QString deliveryText = msg.delivery.has_value()
                                         ? tapback::fmt::formatDeliveryStatus(*msg.delivery, now)
                                         : QString();
        const bool deliveryFailed = msg.delivery.has_value() &&
                                    std::holds_alternative<tapback_ffi::DeliveryStatus::kFailed>(
                                        msg.delivery->get_variant());

        const bool isSearchMatch = !isLocal && matchIds_.contains(messageId);
        const bool isCurrentSearchMatch = isSearchMatch && messageId == currentMatchId_;

        const QString threadId =
            msg.thread_id.has_value() ? QString::fromStdString(*msg.thread_id) : QString();
        const int threadReplyCount = static_cast<int>(std::min<uint32_t>(
            msg.thread_reply_count, static_cast<uint32_t>(std::numeric_limits<int>::max())));
        const bool isThreadRoot =
            !msg.reply.has_value() && !threadId.isEmpty() && threadReplyCount > 0;

        result.push_back(RowData{
            .isLocal = isLocal,
            .messageId = messageId,
            .fromMe = msg.from_me,
            .sender = sender,
            .showSender = false,
            .showTimeHeader = showTimeHeader,
            .timeHeaderText = timeHeaderText,
            .isGroupStart = false,
            .isGroupEnd = false,
            .bodyText = std::move(bodyText),
            .isUnsent = isUnsent,
            .isUnsupported = isUnsupported,
            .edited = edited,
            .hasReply = hasReply,
            .replyText = std::move(replyText),
            .timeText = tapback::fmt::formatMessageTime(msg.at),
            .reactions = isUnsent ? QVariantList{} : buildReactions(msg.reactions),
            .attachments = isUnsent ? QVariantList{} : buildAttachments(msg.attachments),
            .hasSendState = hasSendState,
            .sendStateText = sendStateText,
            .canRetry = canRetry,
            .sendFailed = sendFailed,
            .deliveryText = deliveryText,
            .deliveryFailed = deliveryFailed,
            .isSearchMatch = isSearchMatch,
            .isCurrentSearchMatch = isCurrentSearchMatch,
            .threadId = threadId,
            .threadReplyCount = threadReplyCount,
            .isThreadRoot = isThreadRoot,
            .showReplyQuote = false,
            .showThreadFooter = false,
            .threadFooterText = {},
        });
    }

    const auto canCluster = [&](size_t prevIdx, size_t nextIdx) {
        const RowData &prev = result[prevIdx];
        const RowData &next = result[nextIdx];
        if (threadMode_) {
            if (prevIdx == 0 && threadHasParent_) {
                return false;
            }
        } else {
            if (prev.hasReply != next.hasReply) {
                return false;
            }
            if (prev.hasReply && (prev.threadId.isEmpty() || prev.threadId != next.threadId)) {
                return false;
            }
            if (prev.isThreadRoot) {
                return false;
            }
        }
        return !next.showTimeHeader && prev.fromMe == next.fromMe &&
               (prev.fromMe || prev.sender == next.sender) &&
               (messages[nextIdx].at - messages[prevIdx].at <= kGroupGapMs);
    };

    size_t groupStart = 0;
    for (size_t i = 0; i < result.size(); ++i) {
        const bool clusteredWithPrev = (i > 0) && canCluster(i - 1, i);
        const bool clusteredWithNext = (i + 1 < result.size()) && canCluster(i, i + 1);
        result[i].isGroupStart = !clusteredWithPrev;
        result[i].isGroupEnd = !clusteredWithNext;
        if (result[i].isGroupStart) {
            groupStart = i;
        }
        result[i].showSender =
            isGroup && !result[i].fromMe && !result[i].sender.isEmpty() && result[i].isGroupStart;

        if (threadMode_) {
            result[i].showReplyQuote = false;
            result[i].showThreadFooter = false;
            result[i].threadFooterText.clear();
        } else {
            RowData &row = result[i];
            row.showReplyQuote = row.hasReply && row.isGroupStart;
            const bool directAfterRoot = (groupStart > 0) && result[groupStart - 1].isThreadRoot &&
                                         result[groupStart - 1].threadId == row.threadId;
            const bool showReplyGroupFooter = row.hasReply && row.isGroupEnd &&
                                              !row.threadId.isEmpty() && row.threadReplyCount > 0 &&
                                              (row.threadReplyCount >= 2 || !directAfterRoot);
            row.showThreadFooter = row.isThreadRoot || showReplyGroupFooter;
            if (row.showThreadFooter) {
                row.threadFooterText = (row.threadReplyCount == 1)
                                           ? QStringLiteral("1 reply")
                                           : QStringLiteral("%1 replies").arg(row.threadReplyCount);
            }
        }
    }

    return result;
}

void MessagesModel::emitChangedRuns(int targetOffset, int compareCount,
                                    const std::vector<RowData> &previousRows,
                                    const QList<int> &roles) {
    int i = 0;
    while (i < compareCount) {
        const auto curIdx = static_cast<size_t>(targetOffset + i);
        const auto prevIdx = static_cast<size_t>(i);
        if (rows_[curIdx] == previousRows[prevIdx]) {
            ++i;
            continue;
        }
        int end = i;
        while (end + 1 < compareCount) {
            const auto nextCur = static_cast<size_t>(targetOffset + end + 1);
            const auto nextPrev = static_cast<size_t>(end + 1);
            if (rows_[nextCur] == previousRows[nextPrev]) {
                break;
            }
            ++end;
        }
        emit dataChanged(index(targetOffset + i), index(targetOffset + end), roles);
        i = end + 1;
    }
}
