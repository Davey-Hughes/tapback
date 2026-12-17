#pragma once

#include <QObject>
#include <QPoint>
#include <QPointer>
#include <QRect>
#include <QRegion>
#include <QSettings>
#include <QSize>
#include <QString>
#include <QTimer>
#include <QtQml/qqmlregistration.h>

#include <chrono>
#include <memory>
#include <optional>

class QQuickWindow;

class WindowSettings : public QObject {
    Q_OBJECT
    QML_ELEMENT
    QML_UNCREATABLE("main.cpp creates WindowSettings")
    Q_MOC_INCLUDE(<QQuickWindow>)

    Q_PROPERTY(int sidebarWidth READ sidebarWidth WRITE setSidebarWidth NOTIFY sidebarWidthChanged)
    Q_PROPERTY(qreal windowTextSize READ windowTextSize WRITE setWindowTextSize NOTIFY
                   windowTextSizeChanged)
    Q_PROPERTY(bool knownContactsOnly READ knownContactsOnly WRITE setKnownContactsOnly NOTIFY
                   knownContactsOnlyChanged)
    Q_PROPERTY(bool useImessageBlue READ useImessageBlue WRITE setUseImessageBlue NOTIFY
                   useImessageBlueChanged)

public:
    WindowSettings(std::unique_ptr<QSettings> store, const QString &platform,
                   std::chrono::milliseconds settle = std::chrono::milliseconds(250),
                   QObject *parent = nullptr);
    ~WindowSettings() override;

    static bool places(const QString &platform);
    static std::optional<QString> fileFor(bool mac, const QString &configHome, const QString &home);
    static std::unique_ptr<QSettings> appStore();
    static QPoint placeBack(QPoint place, QSize size, const QRect &room, const QRegion &free);

    Q_INVOKABLE void show(QQuickWindow *window);
    Q_INVOKABLE void keep();

    int sidebarWidth() const;
    Q_INVOKABLE void setSidebarWidth(int width);

    qreal windowTextSize() const;
    Q_INVOKABLE void setWindowTextSize(qreal points);
    Q_INVOKABLE void resetWindowTextSize();

    bool knownContactsOnly() const;
    Q_INVOKABLE void setKnownContactsOnly(bool on);

    bool useImessageBlue() const;
    Q_INVOKABLE void setUseImessageBlue(bool on);

signals:
    void sidebarWidthChanged();
    void windowTextSizeChanged();
    void knownContactsOnlyChanged();
    void useImessageBlueChanged();

protected:
    bool eventFilter(QObject *watched, QEvent *event) override;

private:
    struct Said {
        QSize size;
        QPoint place;
        bool maximized;
        // Maximized or full screen occupies the screen, so its size/place are not the window's own.
        bool whole;
    };

    void restore(QQuickWindow *window);
    void watch(QQuickWindow *window);
    void keepSaid();

    std::unique_ptr<QSettings> store_;
    bool placed_;
    QTimer settled_;
    QPointer<QQuickWindow> window_;
    std::optional<Said> said_;
};
