#include "chats_model.h"
#include "formatters.h"

#include <algorithm>
#include <unordered_set>
#include <utility>

ChatsModel::ChatsModel(QObject *parent)
    : QAbstractListModel(parent), now_(QDateTime::currentDateTime()) {}

int ChatsModel::rowCount(const QModelIndex &parent) const {
    if (parent.isValid()) {
        return 0;
    }
    return static_cast<int>(visible_.size());
}

QVariant ChatsModel::data(const QModelIndex &index, int role) const {
    if (!index.isValid() || index.row() < 0 || index.row() >= static_cast<int>(visible_.size())) {
        return {};
    }
    const Entry &entry = visible_[static_cast<size_t>(index.row())];
    switch (role) {
    case ChatIdRole:
        return static_cast<qint64>(entry.id);
    case GuidRole:
        return entry.guid;
    case Qt::DisplayRole:
    case TitleRole:
        return entry.title;
    case PreviewTextRole:
        return entry.previewText;
    case TimeTextRole:
        return entry.timeText;
    case UnreadRole:
        return entry.unread;
    case IsGroupRole:
        return entry.isGroup;
    case KnownContactRole:
        return entry.knownContact;
    case SearchTermsRole:
        return entry.searchTerms;
    case AvatarInitialsRole:
        return entry.avatarInitials;
    case AvatarColorRole:
        return entry.avatarColor;
    default:
        return {};
    }
}

QHash<int, QByteArray> ChatsModel::roleNames() const {
    return {
        {ChatIdRole, QByteArrayLiteral("chatId")},
        {GuidRole, QByteArrayLiteral("guid")},
        {TitleRole, QByteArrayLiteral("title")},
        {PreviewTextRole, QByteArrayLiteral("previewText")},
        {TimeTextRole, QByteArrayLiteral("timeText")},
        {UnreadRole, QByteArrayLiteral("unread")},
        {IsGroupRole, QByteArrayLiteral("isGroup")},
        {KnownContactRole, QByteArrayLiteral("knownContact")},
        {SearchTermsRole, QByteArrayLiteral("searchTerms")},
        {AvatarInitialsRole, QByteArrayLiteral("avatarInitials")},
        {AvatarColorRole, QByteArrayLiteral("avatarColor")},
    };
}

int ChatsModel::count() const { return static_cast<int>(visible_.size()); }

int ChatsModel::totalCount() const { return static_cast<int>(chats_.size()); }

bool ChatsModel::knownContactsOnly() const { return knownContactsOnly_; }

QString ChatsModel::filterText() const { return filterText_; }

void ChatsModel::setChats(std::vector<tapback_ffi::ChatView> chats, const QDateTime &now) {
    const int oldTotal = totalCount();
    chats_ = std::move(chats);
    now_ = now;
    rebuildVisible();
    if (totalCount() != oldTotal) {
        emit totalCountChanged();
    }
}

void ChatsModel::setKnownContactsOnly(bool on) {
    if (on == knownContactsOnly_) {
        return;
    }
    knownContactsOnly_ = on;
    rebuildVisible();
    emit knownContactsOnlyChanged();
}

void ChatsModel::setFilterText(const QString &text) {
    if (text == filterText_) {
        return;
    }
    filterText_ = text;
    rebuildVisible();
    emit filterTextChanged();
}

int ChatsModel::rowForChatId(qint64 chatId) const {
    for (size_t i = 0; i < visible_.size(); ++i) {
        if (visible_[i].id == chatId) {
            return static_cast<int>(i);
        }
    }
    return -1;
}

std::vector<int64_t> ChatsModel::topChatIds(size_t limit) const {
    const size_t take = std::min(limit, visible_.size());
    std::vector<int64_t> ids;
    ids.reserve(take);
    for (size_t i = 0; i < take; ++i) {
        ids.push_back(visible_[i].id);
    }
    return ids;
}

std::vector<int64_t> ChatsModel::prefetchChatIds(int firstVisibleRow, int visibleCount,
                                                 size_t limit) const {
    if (limit == 0 || visible_.empty()) {
        return {};
    }
    const size_t total = visible_.size();
    const size_t takeLimit = std::min(limit, total);
    std::vector<int64_t> ids;
    ids.reserve(takeLimit);
    std::unordered_set<int64_t> seen;
    seen.reserve(takeLimit);

    const auto appendRow = [&](size_t row) {
        const int64_t chatId = visible_[row].id;
        if (seen.insert(chatId).second) {
            ids.push_back(chatId);
        }
    };

    const int totalInt = static_cast<int>(total);
    const size_t start = static_cast<size_t>(std::clamp(firstVisibleRow, 0, totalInt));
    size_t windowEnd = start;
    if (visibleCount > 0) {
        const int64_t rawEnd =
            static_cast<int64_t>(firstVisibleRow) + static_cast<int64_t>(visibleCount) + 4;
        windowEnd =
            static_cast<size_t>(std::clamp<int64_t>(rawEnd, static_cast<int64_t>(start), totalInt));
    }

    for (size_t i = start; i < windowEnd && ids.size() < takeLimit; ++i) {
        if (visible_[i].unread) {
            appendRow(i);
        }
    }
    for (size_t i = start; i < windowEnd && ids.size() < takeLimit; ++i) {
        appendRow(i);
    }
    for (size_t i = 0; i < total && ids.size() < takeLimit; ++i) {
        appendRow(i);
    }
    return ids;
}

const std::vector<tapback_ffi::ChatView> &ChatsModel::allChats() const { return chats_; }

void ChatsModel::rebuildVisible() {
    const QString needle = filterText_.trimmed();
    std::vector<Entry> nextVisible;
    nextVisible.reserve(chats_.size());

    for (const tapback_ffi::ChatView &chat : chats_) {
        if (knownContactsOnly_ && !chat.known_contact) {
            continue;
        }
        QString title = QString::fromStdString(chat.title);
        QString searchTerms = QString::fromStdString(chat.search_terms);
        if (!needle.isEmpty() && !title.contains(needle, Qt::CaseInsensitive) &&
            !searchTerms.contains(needle, Qt::CaseInsensitive)) {
            continue;
        }
        QString guid = QString::fromStdString(chat.guid);
        QString previewText = chat.last_message_preview.has_value()
                                  ? QString::fromStdString(*chat.last_message_preview)
                                  : QString();
        QString timeText = chat.last_message_at.has_value()
                               ? tapback::fmt::formatChatTime(*chat.last_message_at, now_)
                               : QString();
        QString avatarInitials = tapback::fmt::avatarInitials(title);
        QColor avatarColor = tapback::fmt::avatarColor(guid);
        nextVisible.push_back(Entry{
            .id = chat.id,
            .guid = std::move(guid),
            .title = std::move(title),
            .previewText = std::move(previewText),
            .timeText = std::move(timeText),
            .unread = chat.unread,
            .isGroup = chat.is_group,
            .knownContact = chat.known_contact,
            .searchTerms = std::move(searchTerms),
            .avatarInitials = std::move(avatarInitials),
            .avatarColor = std::move(avatarColor),
        });
    }

    const bool sameOrder = visible_.size() == nextVisible.size() &&
                           std::equal(visible_.begin(), visible_.end(), nextVisible.begin(),
                                      [](const Entry &a, const Entry &b) { return a.id == b.id; });

    if (sameOrder) {
        const int n = static_cast<int>(visible_.size());
        int row = 0;
        while (row < n) {
            const auto idx = static_cast<size_t>(row);
            if (visible_[idx] == nextVisible[idx]) {
                ++row;
                continue;
            }
            int end = row;
            visible_[idx] = std::move(nextVisible[idx]);
            while (end + 1 < n) {
                const auto nextIdx = static_cast<size_t>(end + 1);
                if (visible_[nextIdx] == nextVisible[nextIdx]) {
                    break;
                }
                ++end;
                visible_[nextIdx] = std::move(nextVisible[nextIdx]);
            }
            emit dataChanged(index(row), index(end));
            row = end + 1;
        }
        return;
    }

    const int oldCount = count();
    beginResetModel();
    visible_ = std::move(nextVisible);
    endResetModel();
    if (count() != oldCount) {
        emit countChanged();
    }
}
