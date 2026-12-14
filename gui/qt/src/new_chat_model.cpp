#include "new_chat_model.h"
#include "formatters.h"

#include <QtGlobal>

#include <algorithm>
#include <cstddef>
#include <string_view>
#include <utility>

namespace {

std::optional<std::string_view> extractGuidHandle(std::string_view guid) {
    constexpr std::string_view kSeparator = ";-;";
    const size_t pos = guid.rfind(kSeparator);
    if (pos == std::string_view::npos) {
        return std::nullopt;
    }
    return guid.substr(pos + kSeparator.size());
}

QString formatExistingSubtitle(const tapback_ffi::ChatView &chat, const QString &title,
                               const QDateTime &now) {
    if (const auto handle = extractGuidHandle(chat.guid); handle && !handle->empty()) {
        const QString handleText =
            QString::fromUtf8(handle->data(), static_cast<qsizetype>(handle->size()));
        if (handleText != title) {
            return handleText;
        }
    }
    if (chat.last_message_at.has_value()) {
        return tapback::fmt::formatChatTime(*chat.last_message_at, now);
    }
    return {};
}

bool chatMatchesHandle(const tapback_ffi::ChatView &chat, const std::string &needle,
                       const NewChatModel::HandleMatcher &handlesMatch) {
    if (chat.is_group) {
        return false;
    }
    if (const auto handle = extractGuidHandle(chat.guid)) {
        return handlesMatch(std::string(*handle), needle);
    }
    return handlesMatch(chat.title, needle);
}

} // namespace

NewChatModel::NewChatModel(HandleMatcher handlesMatch, HandleValidator validateDirectHandle,
                           QObject *parent)
    : QAbstractListModel(parent), handlesMatch_(std::move(handlesMatch)),
      validateDirectHandle_(std::move(validateDirectHandle)), now_(QDateTime::currentDateTime()) {
    Q_ASSERT(handlesMatch_);
    Q_ASSERT(validateDirectHandle_);
}

int NewChatModel::rowCount(const QModelIndex &parent) const {
    if (parent.isValid()) {
        return 0;
    }
    return static_cast<int>(rows_.size());
}

QVariant NewChatModel::data(const QModelIndex &index, int role) const {
    if (!index.isValid() || index.row() < 0 || index.row() >= static_cast<int>(rows_.size())) {
        return {};
    }
    const Row &row = rows_[static_cast<size_t>(index.row())];
    switch (role) {
    case IsDirectRole:
        return row.isDirect;
    case ChatIdRole:
        return static_cast<qint64>(row.chatId);
    case Qt::DisplayRole:
    case TitleRole:
        return row.title;
    case SubtitleRole:
        return row.subtitle;
    case DirectToRole:
        return row.directTo;
    default:
        return {};
    }
}

QHash<int, QByteArray> NewChatModel::roleNames() const {
    return {
        {IsDirectRole, QByteArrayLiteral("isDirect")},
        {ChatIdRole, QByteArrayLiteral("chatId")},
        {TitleRole, QByteArrayLiteral("title")},
        {SubtitleRole, QByteArrayLiteral("subtitle")},
        {DirectToRole, QByteArrayLiteral("directTo")},
    };
}

int NewChatModel::count() const { return static_cast<int>(rows_.size()); }

QString NewChatModel::query() const { return query_; }

void NewChatModel::setChats(const std::vector<tapback_ffi::ChatView> &chats, const QDateTime &now) {
    chats_ = chats;
    now_ = now;
    rebuild();
}

void NewChatModel::setQuery(const QString &query) {
    if (query == query_) {
        return;
    }
    query_ = query;
    rebuild();
    emit queryChanged();
}

std::optional<NewChatModel::Target> NewChatModel::targetAt(int row) const {
    if (row < 0 || row >= static_cast<int>(rows_.size())) {
        return std::nullopt;
    }
    const Row &entry = rows_[static_cast<size_t>(row)];
    return Target{
        .isDirect = entry.isDirect,
        .chatId = entry.chatId,
        .directTo = entry.directTo,
    };
}

void NewChatModel::rebuild() {
    const QString needle = query_.trimmed();
    const std::string needleStd = needle.toStdString();
    std::vector<Row> nextRows;
    nextRows.reserve(chats_.size() + 1);
    bool exactHandleMatch = false;

    for (const tapback_ffi::ChatView &chat : chats_) {
        if (chat.is_group) {
            continue;
        }
        const bool handleMatched =
            !needle.isEmpty() && chatMatchesHandle(chat, needleStd, handlesMatch_);
        exactHandleMatch = exactHandleMatch || handleMatched;

        QString title = QString::fromStdString(chat.title);
        if (!needle.isEmpty() && !handleMatched && !title.contains(needle, Qt::CaseInsensitive) &&
            !QString::fromStdString(chat.search_terms).contains(needle, Qt::CaseInsensitive)) {
            continue;
        }

        QString subtitle = formatExistingSubtitle(chat, title, now_);
        nextRows.push_back(Row{
            .isDirect = false,
            .chatId = chat.id,
            .title = std::move(title),
            .subtitle = std::move(subtitle),
            .directTo = QString(),
        });
    }

    if (!needle.isEmpty() && !exactHandleMatch) {
        if (const std::optional<std::string> validated = validateDirectHandle_(needleStd)) {
            const QString directTo = QString::fromStdString(*validated);
            nextRows.push_back(Row{
                .isDirect = true,
                .chatId = 0,
                .title = QStringLiteral("Start new chat with %1").arg(directTo),
                .subtitle = QStringLiteral("New 1:1 conversation"),
                .directTo = directTo,
            });
        }
    }

    const bool sameOrder =
        rows_.size() == nextRows.size() &&
        std::equal(rows_.begin(), rows_.end(), nextRows.begin(), [](const Row &a, const Row &b) {
            return a.isDirect == b.isDirect && a.chatId == b.chatId && a.directTo == b.directTo;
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
    beginResetModel();
    rows_ = std::move(nextRows);
    endResetModel();
    if (count() != oldCount) {
        emit countChanged();
    }
}
