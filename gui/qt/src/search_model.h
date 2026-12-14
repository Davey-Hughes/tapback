#pragma once

#include "tapback_ffi.hpp"

#include <QAbstractListModel>
#include <QDateTime>
#include <QString>
#include <QtQml/qqmlregistration.h>

#include <cstdint>
#include <optional>
#include <vector>

class SearchModel : public QAbstractListModel {
    Q_OBJECT
    QML_ELEMENT
    QML_UNCREATABLE("SessionBridge owns SearchModel")

    Q_PROPERTY(int count READ count NOTIFY countChanged)
    Q_PROPERTY(int chatMatchCount READ chatMatchCount NOTIFY chatMatchCountChanged)
    Q_PROPERTY(int messageHitCount READ messageHitCount NOTIFY messageHitCountChanged)
    Q_PROPERTY(QString query READ query NOTIFY queryChanged)
    Q_PROPERTY(bool searching READ searching NOTIFY searchingChanged)
    Q_PROPERTY(bool unsupported READ unsupported NOTIFY unsupportedChanged)
    Q_PROPERTY(QString errorText READ errorText NOTIFY errorTextChanged)

public:
    enum Role {
        RowKindRole = Qt::UserRole + 1,
        SectionRole,
        ChatIdRole,
        ChatTitleRole,
        MessageIdRole,
        SenderRole,
        FromMeRole,
        SnippetRole,
        TimeTextRole,
        AtRole,
        UnreadRole,
        IsGroupRole,
    };
    Q_ENUM(Role)

    struct RowTarget {
        bool isMessage = false;
        int64_t chatId = 0;
        int64_t messageId = 0;
        int64_t at = 0;
    };

    explicit SearchModel(QObject *parent = nullptr);

    int rowCount(const QModelIndex &parent = QModelIndex()) const override;
    QVariant data(const QModelIndex &index, int role = Qt::DisplayRole) const override;
    QHash<int, QByteArray> roleNames() const override;

    int count() const;
    int chatMatchCount() const;
    int messageHitCount() const;
    QString query() const;
    bool searching() const;
    bool unsupported() const;
    QString errorText() const;

    void setChats(const std::vector<tapback_ffi::ChatView> &chats, const QDateTime &now);
    void setQuery(const QString &query);
    void setSearching(bool searching);
    void setSearchResults(std::vector<tapback_ffi::SearchHitView> hits, bool unsupported,
                          const QString &errorText, const QDateTime &now);
    void clearResults();
    std::optional<RowTarget> targetAt(int row) const;

signals:
    void countChanged();
    void chatMatchCountChanged();
    void messageHitCountChanged();
    void queryChanged();
    void searchingChanged();
    void unsupportedChanged();
    void errorTextChanged();

private:
    struct Row {
        bool isMessage = false;
        int64_t chatId = 0;
        QString chatTitle;
        int64_t messageId = 0;
        QString sender;
        bool fromMe = false;
        QString snippet;
        QString timeText;
        int64_t at = 0;
        bool unread = false;
        bool isGroup = false;

        bool operator==(const Row &) const = default;
    };

    void rebuild();

    std::vector<tapback_ffi::ChatView> chats_;
    std::vector<tapback_ffi::SearchHitView> hits_;
    std::vector<Row> rows_;
    QDateTime now_;
    QString query_;
    int chatMatchCount_ = 0;
    int messageHitCount_ = 0;
    bool searching_ = false;
    bool unsupported_ = false;
    QString errorText_;
};
