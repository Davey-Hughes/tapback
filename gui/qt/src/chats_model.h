#pragma once

#include "tapback_ffi.hpp"

#include <QAbstractListModel>
#include <QColor>
#include <QDateTime>
#include <QString>
#include <QtQml/qqmlregistration.h>

#include <cstddef>
#include <cstdint>
#include <vector>

class ChatsModel : public QAbstractListModel {
    Q_OBJECT
    QML_ELEMENT
    QML_UNCREATABLE("SessionBridge owns ChatsModel")

    Q_PROPERTY(int count READ count NOTIFY countChanged)
    Q_PROPERTY(int totalCount READ totalCount NOTIFY totalCountChanged)
    Q_PROPERTY(bool knownContactsOnly READ knownContactsOnly WRITE setKnownContactsOnly NOTIFY
                   knownContactsOnlyChanged)
    Q_PROPERTY(QString filterText READ filterText WRITE setFilterText NOTIFY filterTextChanged)

public:
    enum Role {
        ChatIdRole = Qt::UserRole + 1,
        GuidRole,
        TitleRole,
        PreviewTextRole,
        TimeTextRole,
        UnreadRole,
        IsGroupRole,
        KnownContactRole,
        SearchTermsRole,
        AvatarInitialsRole,
        AvatarColorRole,
    };
    Q_ENUM(Role)

    explicit ChatsModel(QObject *parent = nullptr);

    int rowCount(const QModelIndex &parent = QModelIndex()) const override;
    QVariant data(const QModelIndex &index, int role = Qt::DisplayRole) const override;
    QHash<int, QByteArray> roleNames() const override;

    int count() const;
    int totalCount() const;
    bool knownContactsOnly() const;
    QString filterText() const;

    void setChats(std::vector<tapback_ffi::ChatView> chats, const QDateTime &now);
    void setKnownContactsOnly(bool on);
    void setFilterText(const QString &text);

    Q_INVOKABLE int rowForChatId(qint64 chatId) const;
    std::vector<int64_t> topChatIds(size_t limit) const;
    std::vector<int64_t> prefetchChatIds(int firstVisibleRow, int visibleCount, size_t limit) const;
    const std::vector<tapback_ffi::ChatView> &allChats() const;

signals:
    void countChanged();
    void totalCountChanged();
    void knownContactsOnlyChanged();
    void filterTextChanged();

private:
    struct Entry {
        int64_t id = 0;
        QString guid;
        QString title;
        QString previewText;
        QString timeText;
        bool unread = false;
        bool isGroup = false;
        bool knownContact = false;
        QString searchTerms;
        QString avatarInitials;
        QColor avatarColor;

        bool operator==(const Entry &) const = default;
    };

    void rebuildVisible();

    std::vector<tapback_ffi::ChatView> chats_;
    std::vector<Entry> visible_;
    QDateTime now_;
    bool knownContactsOnly_ = false;
    QString filterText_;
};
