#pragma once

#include "tapback_ffi.hpp"

#include <QAbstractListModel>
#include <QDateTime>
#include <QString>
#include <QtQml/qqmlregistration.h>

#include <cstdint>
#include <functional>
#include <optional>
#include <string>
#include <vector>

class NewChatModel : public QAbstractListModel {
    Q_OBJECT
    QML_ELEMENT
    QML_UNCREATABLE("SessionBridge owns NewChatModel")

    Q_PROPERTY(int count READ count NOTIFY countChanged)
    Q_PROPERTY(QString query READ query WRITE setQuery NOTIFY queryChanged)

public:
    using HandleMatcher = std::function<bool(const std::string &, const std::string &)>;
    using HandleValidator = std::function<std::optional<std::string>(const std::string &)>;

    enum Role {
        IsDirectRole = Qt::UserRole + 1,
        ChatIdRole,
        TitleRole,
        SubtitleRole,
        DirectToRole,
    };
    Q_ENUM(Role)

    struct Target {
        bool isDirect = false;
        int64_t chatId = 0;
        QString directTo;
    };

    explicit NewChatModel(HandleMatcher handlesMatch, HandleValidator validateDirectHandle,
                          QObject *parent = nullptr);

    int rowCount(const QModelIndex &parent = QModelIndex()) const override;
    QVariant data(const QModelIndex &index, int role = Qt::DisplayRole) const override;
    QHash<int, QByteArray> roleNames() const override;

    int count() const;
    QString query() const;

    void setChats(const std::vector<tapback_ffi::ChatView> &chats, const QDateTime &now);
    void setQuery(const QString &query);
    std::optional<Target> targetAt(int row) const;

signals:
    void countChanged();
    void queryChanged();

private:
    struct Row {
        bool isDirect = false;
        int64_t chatId = 0;
        QString title;
        QString subtitle;
        QString directTo;

        bool operator==(const Row &) const = default;
    };

    void rebuild();

    HandleMatcher handlesMatch_;
    HandleValidator validateDirectHandle_;
    std::vector<tapback_ffi::ChatView> chats_;
    std::vector<Row> rows_;
    QDateTime now_;
    QString query_;
};
