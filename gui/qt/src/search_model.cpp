#include "search_model.h"
#include "formatters.h"

#include <algorithm>
#include <cstddef>
#include <utility>

namespace {

QString collapseControlChars(const std::string &text) {
    QString out = QString::fromStdString(text);
    for (QChar &ch : out) {
        if (ch.category() == QChar::Other_Control) {
            ch = QLatin1Char(' ');
        }
    }
    return out;
}

} // namespace

SearchModel::SearchModel(QObject *parent)
    : QAbstractListModel(parent), now_(QDateTime::currentDateTime()) {}

int SearchModel::rowCount(const QModelIndex &parent) const {
    if (parent.isValid()) {
        return 0;
    }
    return static_cast<int>(rows_.size());
}

QVariant SearchModel::data(const QModelIndex &index, int role) const {
    if (!index.isValid() || index.row() < 0 || index.row() >= static_cast<int>(rows_.size())) {
        return {};
    }
    const Row &row = rows_[static_cast<size_t>(index.row())];
    switch (role) {
    case RowKindRole:
        return row.isMessage ? QStringLiteral("message") : QStringLiteral("chat");
    case SectionRole:
        return row.isMessage ? QStringLiteral("Messages") : QStringLiteral("Chats");
    case ChatIdRole:
        return static_cast<qint64>(row.chatId);
    case Qt::DisplayRole:
        return row.isMessage ? row.snippet : row.chatTitle;
    case ChatTitleRole:
        return row.chatTitle;
    case MessageIdRole:
        return static_cast<qint64>(row.messageId);
    case SenderRole:
        return row.sender;
    case FromMeRole:
        return row.fromMe;
    case SnippetRole:
        return row.snippet;
    case TimeTextRole:
        return row.timeText;
    case AtRole:
        return static_cast<qint64>(row.at);
    case UnreadRole:
        return row.unread;
    case IsGroupRole:
        return row.isGroup;
    default:
        return {};
    }
}

QHash<int, QByteArray> SearchModel::roleNames() const {
    return {
        {RowKindRole, QByteArrayLiteral("rowKind")},
        {SectionRole, QByteArrayLiteral("section")},
        {ChatIdRole, QByteArrayLiteral("chatId")},
        {ChatTitleRole, QByteArrayLiteral("chatTitle")},
        {MessageIdRole, QByteArrayLiteral("messageId")},
        {SenderRole, QByteArrayLiteral("sender")},
        {FromMeRole, QByteArrayLiteral("fromMe")},
        {SnippetRole, QByteArrayLiteral("snippet")},
        {TimeTextRole, QByteArrayLiteral("timeText")},
        {AtRole, QByteArrayLiteral("at")},
        {UnreadRole, QByteArrayLiteral("unread")},
        {IsGroupRole, QByteArrayLiteral("isGroup")},
    };
}

int SearchModel::count() const { return static_cast<int>(rows_.size()); }

int SearchModel::chatMatchCount() const { return chatMatchCount_; }

int SearchModel::messageHitCount() const { return messageHitCount_; }

QString SearchModel::query() const { return query_; }

bool SearchModel::searching() const { return searching_; }

bool SearchModel::unsupported() const { return unsupported_; }

QString SearchModel::errorText() const { return errorText_; }

void SearchModel::setChats(const std::vector<tapback_ffi::ChatView> &chats, const QDateTime &now) {
    chats_ = chats;
    now_ = now;
    rebuild();
}

void SearchModel::setQuery(const QString &query) {
    if (query == query_) {
        return;
    }
    query_ = query;
    rebuild();
    emit queryChanged();
}

void SearchModel::setSearching(bool searching) {
    if (searching == searching_) {
        return;
    }
    searching_ = searching;
    emit searchingChanged();
}

void SearchModel::setSearchResults(std::vector<tapback_ffi::SearchHitView> hits, bool unsupported,
                                   const QString &errorText, const QDateTime &now) {
    const bool searchingChangedNow = searching_;
    const bool unsupportedChangedNow = unsupported_ != unsupported;
    const bool errorChangedNow = errorText_ != errorText;

    searching_ = false;
    unsupported_ = unsupported;
    errorText_ = errorText;
    hits_ = std::move(hits);
    now_ = now;
    rebuild();

    if (searchingChangedNow) {
        emit searchingChanged();
    }
    if (unsupportedChangedNow) {
        emit unsupportedChanged();
    }
    if (errorChangedNow) {
        emit errorTextChanged();
    }
}

void SearchModel::clearResults() {
    const bool searchingChangedNow = searching_;
    const bool unsupportedChangedNow = unsupported_;
    const bool errorChangedNow = !errorText_.isEmpty();

    searching_ = false;
    unsupported_ = false;
    errorText_.clear();
    hits_.clear();
    rebuild();

    if (searchingChangedNow) {
        emit searchingChanged();
    }
    if (unsupportedChangedNow) {
        emit unsupportedChanged();
    }
    if (errorChangedNow) {
        emit errorTextChanged();
    }
}

std::optional<SearchModel::RowTarget> SearchModel::targetAt(int row) const {
    if (row < 0 || row >= static_cast<int>(rows_.size())) {
        return std::nullopt;
    }
    const Row &entry = rows_[static_cast<size_t>(row)];
    return RowTarget{
        .isMessage = entry.isMessage,
        .chatId = entry.chatId,
        .messageId = entry.messageId,
        .at = entry.at,
    };
}

void SearchModel::rebuild() {
    const QString needle = query_.trimmed();
    std::vector<Row> nextRows;
    nextRows.reserve(chats_.size() + (needle.isEmpty() ? 0 : hits_.size()));
    int nextChatMatchCount = 0;
    int nextMessageHitCount = 0;

    for (const tapback_ffi::ChatView &chat : chats_) {
        QString title = QString::fromStdString(chat.title);
        if (!needle.isEmpty()) {
            const QString searchTerms = QString::fromStdString(chat.search_terms);
            if (!title.contains(needle, Qt::CaseInsensitive) &&
                !searchTerms.contains(needle, Qt::CaseInsensitive)) {
                continue;
            }
        }
        QString timeText = chat.last_message_at.has_value()
                               ? tapback::fmt::formatChatTime(*chat.last_message_at, now_)
                               : QString();
        nextRows.push_back(Row{
            .isMessage = false,
            .chatId = chat.id,
            .chatTitle = std::move(title),
            .messageId = 0,
            .sender = QString(),
            .fromMe = false,
            .snippet = QString(),
            .timeText = std::move(timeText),
            .at = 0,
            .unread = chat.unread,
            .isGroup = chat.is_group,
        });
        ++nextChatMatchCount;
    }

    if (!needle.isEmpty()) {
        for (const tapback_ffi::SearchHitView &hit : hits_) {
            nextRows.push_back(Row{
                .isMessage = true,
                .chatId = hit.chat_id,
                .chatTitle = QString::fromStdString(hit.chat_title),
                .messageId = hit.message_id,
                .sender = hit.sender.has_value() ? QString::fromStdString(*hit.sender) : QString(),
                .fromMe = hit.from_me,
                .snippet = collapseControlChars(hit.text),
                .timeText = tapback::fmt::formatChatTime(hit.at, now_),
                .at = hit.at,
                .unread = false,
                .isGroup = false,
            });
            ++nextMessageHitCount;
        }
    }

    const bool sameOrder =
        rows_.size() == nextRows.size() &&
        std::equal(rows_.begin(), rows_.end(), nextRows.begin(), [](const Row &a, const Row &b) {
            return a.isMessage == b.isMessage && a.chatId == b.chatId && a.messageId == b.messageId;
        });

    if (sameOrder) {
        const int n = static_cast<int>(rows_.size());
        int row = 0;
        while (row < n) {
            const auto idx = static_cast<size_t>(row);
            if (rows_[idx] == nextRows[idx]) {
                ++row;
                continue;
            }
            int end = row;
            rows_[idx] = std::move(nextRows[idx]);
            while (end + 1 < n) {
                const auto nextIdx = static_cast<size_t>(end + 1);
                if (rows_[nextIdx] == nextRows[nextIdx]) {
                    break;
                }
                ++end;
                rows_[nextIdx] = std::move(nextRows[nextIdx]);
            }
            emit dataChanged(index(row), index(end));
            row = end + 1;
        }
        return;
    }

    const int oldCount = count();
    const int oldChatMatchCount = chatMatchCount_;
    const int oldMessageHitCount = messageHitCount_;
    beginResetModel();
    rows_ = std::move(nextRows);
    chatMatchCount_ = nextChatMatchCount;
    messageHitCount_ = nextMessageHitCount;
    endResetModel();
    if (count() != oldCount) {
        emit countChanged();
    }
    if (chatMatchCount_ != oldChatMatchCount) {
        emit chatMatchCountChanged();
    }
    if (messageHitCount_ != oldMessageHitCount) {
        emit messageHitCountChanged();
    }
}
