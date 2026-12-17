#include "window_settings.h"

#include <QCoreApplication>
#include <QDir>
#include <QEvent>
#include <QFontInfo>
#include <QGuiApplication>
#include <QList>
#include <QMetaType>
#include <QQuickWindow>
#include <QScreen>
#include <QVariant>

#include <algorithm>
#include <cmath>

namespace {

const QString kSizeKey = QStringLiteral("window/size");
const QString kPlaceKey = QStringLiteral("window/place");
const QString kMaximizedKey = QStringLiteral("window/maximized");
const QString kSidebarWidthKey = QStringLiteral("ui/sidebarWidth");
const QString kWindowTextSizeKey = QStringLiteral("ui/windowTextSize");
const QString kKnownContactsOnlyKey = QStringLiteral("ui/knownContactsOnly");
const QString kUseImessageBlueKey = QStringLiteral("appearance/useImessageBlue");

const QSize kDefaultWindowSize(1080, 720);
constexpr int kDefaultSidebarWidth = 280;
constexpr int kMinSidebarWidth = 180;
constexpr int kMaxSidebarWidth = 520;
constexpr qreal kMinTextSize = 8.0;
constexpr qreal kMaxTextSize = 24.0;
constexpr qreal kFallbackTextSize = 10.0;

qreal halfPoint(qreal points) { return std::round(points * 2.0) / 2.0; }

qreal platformSize() {
    // Prefer the configured point size; headless containers without system fonts make QFontInfo
    // return -1 even after setPointSizeF, and QML rejects font.pointSize <= 0.
    const QFont font = QGuiApplication::font();
    qreal size = font.pointSizeF();
    if (!(size > 0.0)) {
        size = QFontInfo(font).pointSizeF();
    }
    const qreal resolved = size > 0.0 ? size : kFallbackTextSize;
    return halfPoint(std::clamp(resolved, kMinTextSize, kMaxTextSize));
}

const QScreen *screenFor(QPoint place, QSize size) {
    if (const QScreen *holding = QGuiApplication::screenAt(place)) {
        return holding;
    }
    const QScreen *most = nullptr;
    qint64 mostShown = 0;
    const QList<QScreen *> screens = QGuiApplication::screens();
    for (const QScreen *each : screens) {
        const QRect part = each->availableGeometry().intersected(QRect(place, size));
        const qint64 shown = qint64(part.width()) * part.height();
        if (shown > mostShown) {
            most = each;
            mostShown = shown;
        }
    }
    return most;
}

} // namespace

WindowSettings::WindowSettings(std::unique_ptr<QSettings> store, const QString &platform,
                               std::chrono::milliseconds settle, QObject *parent)
    : QObject(parent), store_(std::move(store)), placed_(places(platform)) {
    Q_ASSERT(store_ != nullptr);
    settled_.setSingleShot(true);
    settled_.setInterval(settle);
    connect(&settled_, &QTimer::timeout, this, [this] {
        // Re-read frame position on settle because window managers can report frame margins late.
        if (placed_ && said_ && window_ && window_->isVisible() && !window_->parent()) {
            said_->place = window_->framePosition();
        }
        keepSaid();
        store_->sync();
    });
    if (qobject_cast<QGuiApplication *>(QCoreApplication::instance())) {
        QCoreApplication::instance()->installEventFilter(this);
    }
}

WindowSettings::~WindowSettings() { keep(); }

bool WindowSettings::eventFilter(QObject *watched, QEvent *event) {
    if (event->type() == QEvent::ApplicationFontChange && watched == QCoreApplication::instance()) {
        emit windowTextSizeChanged();
    }
    return QObject::eventFilter(watched, event);
}

bool WindowSettings::places(const QString &platform) {
    return !platform.startsWith(QStringLiteral("wayland"));
}

std::optional<QString> WindowSettings::fileFor(bool mac, const QString &configHome,
                                               const QString &home) {
    const QString file = QStringLiteral("tapback/tapback-qt.conf");
    if (QDir::isAbsolutePath(configHome)) {
        return QDir(configHome).filePath(file);
    }
    if (mac) {
        return std::nullopt;
    }
    return QDir(home).filePath(QStringLiteral(".config/") + file);
}

std::unique_ptr<QSettings> WindowSettings::appStore() {
#ifdef Q_OS_MACOS
    constexpr bool mac = true;
#else
    constexpr bool mac = false;
#endif
    const std::optional<QString> file =
        fileFor(mac, qEnvironmentVariable("XDG_CONFIG_HOME"), QDir::homePath());
    return file ? std::make_unique<QSettings>(*file, QSettings::IniFormat)
                : std::make_unique<QSettings>();
}

QPoint WindowSettings::placeBack(QPoint place, QSize size, const QRect &room, const QRegion &free) {
    if (QRegion(QRect(place, size)).subtracted(free).isEmpty()) {
        return place;
    }
    // Keep top-left corner in `room` even if `size` exceeds `room` (std::clamp fails when min >
    // max).
    return {std::max(room.x(), std::min(place.x(), room.x() + room.width() - size.width())),
            std::max(room.y(), std::min(place.y(), room.y() + room.height() - size.height()))};
}

void WindowSettings::restore(QQuickWindow *window) {
    QSize size = kDefaultWindowSize;
    const QSize keptSize = store_->value(kSizeKey).toSize();
    if (keptSize.isValid() && !keptSize.isEmpty()) {
        size = keptSize;
    }

    std::optional<QPoint> place;
    const QVariant rawPlace = store_->value(kPlaceKey);
    const int placeType = rawPlace.metaType().id();
    // Require an actual point type because QVariant("corrupt").toPoint() silently yields (0, 0).
    if (placed_ && (placeType == QMetaType::QPoint || placeType == QMetaType::QPointF)) {
        place = rawPlace.toPoint();
    }

    const QScreen *const there = place ? screenFor(*place, size) : nullptr;
    if (const QScreen *bound = there ? there : window->screen()) {
        size = size.boundedTo(bound->availableSize());
    }
    size = size.expandedTo(window->minimumSize());
    window->resize(size);
    if (!there) {
        return;
    }

    QRegion free;
    const QList<QScreen *> screens = there->virtualSiblings();
    for (const QScreen *each : screens) {
        free += each->availableGeometry();
    }
    window->setFramePosition(placeBack(*place, size, there->availableGeometry(), free));
}

void WindowSettings::watch(QQuickWindow *window) {
    if (window_ && window_ != window) {
        keepSaid();
        disconnect(window_, nullptr, this, nullptr);
    }
    window_ = window;
    const auto read = [this, window] {
        if (window->parent()) {
            return;
        }
        const Qt::WindowStates states = window->windowStates();
        said_ = Said{
            window->size(),
            window->framePosition(),
            states.testFlag(Qt::WindowMaximized),
            (states & (Qt::WindowMaximized | Qt::WindowFullScreen)) != 0,
        };
        settled_.start();
    };
    connect(window, &QWindow::widthChanged, this, read);
    connect(window, &QWindow::heightChanged, this, read);
    connect(window, &QWindow::xChanged, this, read);
    connect(window, &QWindow::yChanged, this, read);
    connect(window, &QWindow::windowStateChanged, this, read);
}

void WindowSettings::show(QQuickWindow *window) {
    if (!window) {
        return;
    }
    restore(window);
    window->show();
    if (store_->value(kMaximizedKey).toString() == QLatin1String("true")) {
        window->showMaximized();
    }
    if (window_ != window) {
        watch(window);
    }
}

void WindowSettings::keepSaid() {
    settled_.stop();
    if (!said_) {
        return;
    }
    store_->setValue(kMaximizedKey, said_->maximized);
    if (!said_->whole) {
        store_->setValue(kSizeKey, said_->size);
        if (placed_) {
            store_->setValue(kPlaceKey, said_->place);
        }
    }
    said_.reset();
}

void WindowSettings::keep() {
    keepSaid();
    // Disconnect on keep so hiding or tearing down the window afterwards cannot overwrite geometry.
    if (window_) {
        disconnect(window_, nullptr, this, nullptr);
        window_.clear();
    }
    store_->sync();
}

int WindowSettings::sidebarWidth() const {
    bool ok = false;
    const int kept = store_->value(kSidebarWidthKey).toInt(&ok);
    if (!ok) {
        return kDefaultSidebarWidth;
    }
    return std::clamp(kept, kMinSidebarWidth, kMaxSidebarWidth);
}

void WindowSettings::setSidebarWidth(int width) {
    const int clamped = std::clamp(width, kMinSidebarWidth, kMaxSidebarWidth);
    if (clamped == sidebarWidth()) {
        return;
    }
    store_->setValue(kSidebarWidthKey, clamped);
    emit sidebarWidthChanged();
}

qreal WindowSettings::windowTextSize() const {
    bool ok = false;
    const qreal kept = store_->value(kWindowTextSizeKey).toReal(&ok);
    if (!ok || !(kept >= kMinTextSize && kept <= kMaxTextSize)) {
        return platformSize();
    }
    return halfPoint(kept);
}

void WindowSettings::setWindowTextSize(qreal points) {
    if (!std::isfinite(points)) {
        return;
    }
    const qreal was = windowTextSize();
    const qreal clamped = halfPoint(std::clamp(points, kMinTextSize, kMaxTextSize));
    if (clamped == platformSize()) {
        store_->remove(kWindowTextSizeKey);
    } else {
        store_->setValue(kWindowTextSizeKey, clamped);
    }
    if (windowTextSize() != was) {
        emit windowTextSizeChanged();
    }
}

void WindowSettings::resetWindowTextSize() {
    const qreal was = windowTextSize();
    store_->remove(kWindowTextSizeKey);
    if (windowTextSize() != was) {
        emit windowTextSizeChanged();
    }
}

bool WindowSettings::knownContactsOnly() const {
    // Require exact "true" because QVariant("yes").toBool() evaluates true for arbitrary text.
    return store_->value(kKnownContactsOnlyKey).toString() == QLatin1String("true");
}

void WindowSettings::setKnownContactsOnly(bool on) {
    if (on == knownContactsOnly()) {
        return;
    }
    store_->setValue(kKnownContactsOnlyKey, on);
    emit knownContactsOnlyChanged();
}

bool WindowSettings::useImessageBlue() const {
    // Require exact "true" because QVariant("yes").toBool() evaluates true for arbitrary text.
    return store_->value(kUseImessageBlueKey).toString() == QLatin1String("true");
}

void WindowSettings::setUseImessageBlue(bool on) {
    if (on == useImessageBlue()) {
        return;
    }
    store_->setValue(kUseImessageBlueKey, on);
    emit useImessageBlueChanged();
}
