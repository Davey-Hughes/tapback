#include "offscreen_main.h"
#include "window_settings.h"

#include <QDir>
#include <QFile>
#include <QFont>
#include <QFontInfo>
#include <QGuiApplication>
#include <QPoint>
#include <QQuickWindow>
#include <QRect>
#include <QRegion>
#include <QScopeGuard>
#include <QScreen>
#include <QSettings>
#include <QSignalBlocker>
#include <QSignalSpy>
#include <QSize>
#include <QTemporaryDir>
#include <QTest>

#include <algorithm>
#include <chrono>
#include <cmath>
#include <limits>
#include <memory>
#include <optional>

namespace {

// How far the offscreen QPA plugin's window frame extends above and left of client coordinates.
const QPoint kOffscreenFrame(2, 2);

std::unique_ptr<QSettings> storeIn(const QTemporaryDir &dir) {
    return std::make_unique<QSettings>(dir.filePath(QStringLiteral("tapback-qt.conf")),
                                       QSettings::IniFormat);
}

bool moveWindow(QQuickWindow &window, QSize size, QPoint place) {
    QSignalSpy wide(&window, &QWindow::widthChanged);
    QSignalSpy high(&window, &QWindow::heightChanged);
    QSignalSpy across(&window, &QWindow::xChanged);
    QSignalSpy down(&window, &QWindow::yChanged);
    window.resize(size);
    window.setPosition(place);
    return QTest::qWaitFor([&] {
        return !wide.isEmpty() && wide.last()[0].toInt() == size.width() && !high.isEmpty() &&
               high.last()[0].toInt() == size.height() && !across.isEmpty() &&
               across.last()[0].toInt() == place.x() && !down.isEmpty() &&
               down.last()[0].toInt() == place.y();
    });
}

qreal platformPointSize() {
    const QFont font = QGuiApplication::font();
    qreal size = font.pointSizeF();
    if (!(size > 0.0)) {
        size = QFontInfo(font).pointSizeF();
    }
    const qreal resolved = size > 0.0 ? size : 10.0;
    return std::round(std::clamp(resolved, 8.0, 24.0) * 2.0) / 2.0;
}

} // namespace

class WindowSettingsTest : public QObject {
    Q_OBJECT

private slots:
    void initTestCase() {
        QVERIFY2(QGuiApplication::screens().size() == 2 &&
                     QGuiApplication::primaryScreen()->availableSize() == QSize(1920, 1080),
                 "run through ctest with the two-screen offscreen JSON config");
    }

    void defaultsAreAppliedOnFirstRun() {
        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        WindowSettings settings(storeIn(dir), QStringLiteral("offscreen"));
        QQuickWindow window;
        settings.show(&window);
        QVERIFY(QTest::qWaitForWindowExposed(&window));

        QCOMPARE(window.size(), QSize(1080, 720));
        QCOMPARE(settings.sidebarWidth(), 280);
        QCOMPARE(settings.windowTextSize(), platformPointSize());
        QVERIFY(!settings.knownContactsOnly());
        QVERIFY(!settings.useImessageBlue());

        // Null window is a safe no-op.
        settings.show(nullptr);
    }

    void roundTripPersistenceAcrossRestart() {
        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        {
            WindowSettings settings(storeIn(dir), QStringLiteral("offscreen"),
                                    std::chrono::hours(1));
            QQuickWindow window;
            settings.show(&window);
            QVERIFY(moveWindow(window, QSize(820, 540), QPoint(60, 50)));

            QSignalSpy sidebarSpy(&settings, &WindowSettings::sidebarWidthChanged);
            settings.setSidebarWidth(340);
            QCOMPARE(sidebarSpy.count(), 1);
            settings.setSidebarWidth(340);
            QCOMPARE(sidebarSpy.count(), 1);

            QSignalSpy fontSpy(&settings, &WindowSettings::windowTextSizeChanged);
            settings.setWindowTextSize(14.3);
            QCOMPARE(fontSpy.count(), 1);
            QCOMPARE(settings.windowTextSize(), 14.5);
            settings.setWindowTextSize(14.5);
            QCOMPARE(fontSpy.count(), 1);

            QSignalSpy knownSpy(&settings, &WindowSettings::knownContactsOnlyChanged);
            settings.setKnownContactsOnly(true);
            QCOMPARE(knownSpy.count(), 1);
            settings.setKnownContactsOnly(true);
            QCOMPARE(knownSpy.count(), 1);

            QSignalSpy blueSpy(&settings, &WindowSettings::useImessageBlueChanged);
            settings.setUseImessageBlue(true);
            QCOMPARE(blueSpy.count(), 1);
            settings.setUseImessageBlue(true);
            QCOMPARE(blueSpy.count(), 1);

            settings.keep();

            // After keep(), closing/moving the disconnected window must not overwrite saved state.
            QVERIFY(moveWindow(window, QSize(640, 420), QPoint(120, 120)));
            window.close();
        }

        {
            QFile file(dir.filePath(QStringLiteral("tapback-qt.conf")));
            QVERIFY(file.open(QIODevice::ReadOnly));
            const QByteArray text = file.readAll();
            QVERIFY2(text.contains("size=@Size(820 540)"), text.constData());
            QVERIFY2(text.contains("sidebarWidth=340"), text.constData());
            QVERIFY2(text.contains("useImessageBlue=true"), text.constData());
        }

        WindowSettings reopened(storeIn(dir), QStringLiteral("offscreen"));
        QQuickWindow window;
        reopened.show(&window);
        QCOMPARE(window.size(), QSize(820, 540));
        QCOMPARE(window.position(), QPoint(60, 50));
        QCOMPARE(reopened.sidebarWidth(), 340);
        QCOMPARE(reopened.windowTextSize(), 14.5);
        QVERIFY(reopened.knownContactsOnly());
        QVERIFY(reopened.useImessageBlue());

        QSignalSpy fontSpy(&reopened, &WindowSettings::windowTextSizeChanged);
        reopened.resetWindowTextSize();
        QCOMPARE(fontSpy.count(), 1);
        QCOMPARE(reopened.windowTextSize(), platformPointSize());
        reopened.resetWindowTextSize();
        QCOMPARE(fontSpy.count(), 1);

        reopened.setKnownContactsOnly(false);
        QVERIFY(!WindowSettings(storeIn(dir), QStringLiteral("offscreen")).knownContactsOnly());

        reopened.setUseImessageBlue(false);
        QVERIFY(!WindowSettings(storeIn(dir), QStringLiteral("offscreen")).useImessageBlue());
    }

    void clampsOffscreenAndCorruptValues() {
        QTemporaryDir dir;
        QVERIFY(dir.isValid());

        // 1. Corrupt non-numeric / negative / huge values in QSettings.
        {
            auto s = storeIn(dir);
            s->setValue(QStringLiteral("window/size"), QSize(-200, 400));
            s->setValue(QStringLiteral("window/place"), QStringLiteral("not-a-point"));
            s->setValue(QStringLiteral("window/maximized"), QStringLiteral("garbage"));
            s->setValue(QStringLiteral("ui/sidebarWidth"), QStringLiteral("wide"));
            s->setValue(QStringLiteral("ui/windowTextSize"), QStringLiteral("huge"));
            s->setValue(QStringLiteral("ui/knownContactsOnly"), QStringLiteral("yes"));
            s->setValue(QStringLiteral("appearance/useImessageBlue"), QStringLiteral("yes"));
            s->sync();
        }
        {
            WindowSettings settings(storeIn(dir), QStringLiteral("offscreen"));
            QQuickWindow window;
            window.setPosition(15, 25);
            settings.show(&window);
            QCOMPARE(window.size(), QSize(1080, 720));
            QCOMPARE(window.position(), QPoint(15, 25));
            QCOMPARE(window.visibility(), QWindow::Windowed);
            QCOMPARE(settings.sidebarWidth(), 280);
            QCOMPARE(settings.windowTextSize(), platformPointSize());
            QVERIFY(!settings.knownContactsOnly());
            QVERIFY(!settings.useImessageBlue());
        }

        // 2. Huge window size clamps to screen availableSize; out-of-range sidebar & font size
        //    clamp or fall back safely.
        {
            auto s = storeIn(dir);
            s->setValue(QStringLiteral("window/size"), QSize(50000, 50000));
            s->setValue(QStringLiteral("window/place"), QPoint(1950, 10));
            s->setValue(QStringLiteral("ui/sidebarWidth"), 50);
            s->setValue(QStringLiteral("ui/windowTextSize"), 2.0);
            s->sync();
        }
        {
            WindowSettings settings(storeIn(dir), QStringLiteral("offscreen"));
            QQuickWindow window;
            settings.show(&window);
            QCOMPARE(window.screen()->name(), QStringLiteral("small"));
            QCOMPARE(window.size(), QSize(1024, 600));
            QCOMPARE(settings.sidebarWidth(), 180);
            QCOMPARE(settings.windowTextSize(), platformPointSize());

            storeIn(dir)->setValue(QStringLiteral("ui/sidebarWidth"), 999);
            storeIn(dir)->setValue(QStringLiteral("ui/windowTextSize"), 40.0);
            QCOMPARE(settings.sidebarWidth(), 520);
            QCOMPARE(settings.windowTextSize(), platformPointSize());

            settings.setSidebarWidth(10);
            QCOMPARE(settings.sidebarWidth(), 180);
            settings.setSidebarWidth(900);
            QCOMPARE(settings.sidebarWidth(), 520);

            settings.setWindowTextSize(4.0);
            QCOMPARE(settings.windowTextSize(), 8.0);
            settings.setWindowTextSize(40.0);
            QCOMPARE(settings.windowTextSize(), 24.0);
            settings.setWindowTextSize(std::numeric_limits<qreal>::quiet_NaN());
            QCOMPARE(settings.windowTextSize(), 24.0);
            settings.setWindowTextSize(platformPointSize());
            QVERIFY(!storeIn(dir)->contains(QStringLiteral("ui/windowTextSize")));
        }

        // 3. Saved position completely off every screen is ignored.
        for (const QPoint &offscreen :
             {QPoint(-30000, -30000), QPoint(-700, 200), QPoint(2000, 700)}) {
            storeIn(dir)->setValue(QStringLiteral("window/size"), QSize(700, 500));
            storeIn(dir)->setValue(QStringLiteral("window/place"), offscreen);
            WindowSettings settings(storeIn(dir), QStringLiteral("offscreen"));
            QQuickWindow window;
            window.setPosition(7, 8);
            settings.show(&window);
            QCOMPARE(window.position(), QPoint(7, 8));
        }

        // 4. Partially off-screen position moves just enough to land back on its screen.
        {
            storeIn(dir)->setValue(QStringLiteral("window/size"), QSize(900, 800));
            storeIn(dir)->setValue(QStringLiteral("window/place"), QPoint(1500, 700));
            WindowSettings settings(storeIn(dir), QStringLiteral("offscreen"));
            QQuickWindow window;
            settings.show(&window);
            QCOMPARE(window.screen()->name(), QStringLiteral("large"));
            QCOMPARE(window.framePosition(), QPoint(1020, 280));
        }
        {
            storeIn(dir)->setValue(QStringLiteral("window/size"), QSize(100, 300));
            storeIn(dir)->setValue(QStringLiteral("window/place"), QPoint(1900, -4));
            WindowSettings settings(storeIn(dir), QStringLiteral("offscreen"));
            QQuickWindow window;
            settings.show(&window);
            QCOMPARE(window.screen()->name(), QStringLiteral("small"));
            QCOMPARE(window.framePosition(), QPoint(1920, 0));
        }
        {
            const QRect room(0, 30, 1920, 1050);
            const QRegion free(room);
            QCOMPARE(WindowSettings::placeBack(QPoint(100, 10), QSize(800, 600), room, free),
                     QPoint(100, 30));
            QCOMPARE(WindowSettings::placeBack(QPoint(100, 10), QSize(800, 1200), room, free),
                     QPoint(100, 30));
        }
    }

    void settleTimerAndDestructorPersistGeometry() {
        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        {
            WindowSettings settings(storeIn(dir), QStringLiteral("offscreen"),
                                    std::chrono::milliseconds(1));
            QQuickWindow window;
            settings.show(&window);
            QVERIFY(moveWindow(window, QSize(760, 520), QPoint(40, 30)));
            QTRY_COMPARE(storeIn(dir)->value(QStringLiteral("window/size")).toSize(),
                         QSize(760, 520));
            QCOMPARE(storeIn(dir)->value(QStringLiteral("window/place")).toPoint(),
                     QPoint(40, 30) - kOffscreenFrame);
        }

        // Destructor flushes unsettled geometry even with a long settle timer.
        {
            WindowSettings settings(storeIn(dir), QStringLiteral("offscreen"),
                                    std::chrono::hours(1));
            QQuickWindow first;
            settings.show(&first);
            QQuickWindow window;
            settings.show(&window);
            QVERIFY(moveWindow(window, QSize(840, 560), QPoint(80, 70)));
        }
        QCOMPARE(storeIn(dir)->value(QStringLiteral("window/size")).toSize(), QSize(840, 560));
        QCOMPARE(storeIn(dir)->value(QStringLiteral("window/place")).toPoint(),
                 QPoint(80, 70) - kOffscreenFrame);
    }

    void waylandOnlyPersistsSizeNotPosition() {
        QVERIFY(!WindowSettings::places(QStringLiteral("wayland")));
        QVERIFY(!WindowSettings::places(QStringLiteral("wayland-egl")));
        QVERIFY(WindowSettings::places(QStringLiteral("xcb")));
        QVERIFY(WindowSettings::places(QStringLiteral("cocoa")));
        QVERIFY(WindowSettings::places(QStringLiteral("offscreen")));

        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        {
            WindowSettings placed(storeIn(dir), QStringLiteral("offscreen"),
                                  std::chrono::milliseconds(1));
            QQuickWindow window;
            placed.show(&window);
            QVERIFY(moveWindow(window, QSize(680, 480), QPoint(40, 30)));
            QTRY_COMPARE(storeIn(dir)->value(QStringLiteral("window/place")).toPoint(),
                         QPoint(40, 30) - kOffscreenFrame);
        }
        {
            WindowSettings wayland(storeIn(dir), QStringLiteral("wayland-egl"),
                                   std::chrono::milliseconds(1));
            QQuickWindow window;
            window.setPosition(5, 6);
            wayland.show(&window);
            QCOMPARE(window.position(), QPoint(5, 6));
            QVERIFY(moveWindow(window, QSize(740, 500), QPoint(90, 80)));
            QTRY_COMPARE(storeIn(dir)->value(QStringLiteral("window/size")).toSize(),
                         QSize(740, 500));
        }
        WindowSettings reopened(storeIn(dir), QStringLiteral("offscreen"));
        QQuickWindow window;
        reopened.show(&window);
        QCOMPARE(window.size(), QSize(740, 500));
        QCOMPARE(window.position(), QPoint(40, 30));
    }

    void maximizedAndFullScreenRestoreProperly() {
        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        {
            WindowSettings settings(storeIn(dir), QStringLiteral("offscreen"),
                                    std::chrono::milliseconds(1));
            QQuickWindow window;
            settings.show(&window);
            QVERIFY(moveWindow(window, QSize(700, 500), QPoint(40, 30)));
            QTRY_COMPARE(storeIn(dir)->value(QStringLiteral("window/size")).toSize(),
                         QSize(700, 500));

            window.showMaximized();
            QTRY_VERIFY(window.width() > 1900 && window.height() > 1000);
            QCOMPARE(window.visibility(), QWindow::Maximized);
            QTRY_VERIFY(storeIn(dir)->value(QStringLiteral("window/maximized")).toBool());
        }
        {
            WindowSettings reopened(storeIn(dir), QStringLiteral("offscreen"));
            QQuickWindow window;
            reopened.show(&window);
            QTRY_COMPARE(window.visibility(), QWindow::Maximized);
            window.showNormal();
            QTRY_COMPARE(window.size(), QSize(700, 500));
        }

        // Fullscreen does not overwrite the saved windowed size or set maximized.
        QTemporaryDir fullDir;
        QVERIFY(fullDir.isValid());
        {
            WindowSettings settings(storeIn(fullDir), QStringLiteral("offscreen"),
                                    std::chrono::milliseconds(1));
            QQuickWindow window;
            settings.show(&window);
            QVERIFY(moveWindow(window, QSize(700, 500), QPoint(40, 30)));
            QTRY_COMPARE(storeIn(fullDir)->value(QStringLiteral("window/size")).toSize(),
                         QSize(700, 500));
            window.showFullScreen();
            QTRY_COMPARE(window.size(), QSize(1920, 1080));
            QTest::qWait(20);
        }
        QCOMPARE(storeIn(fullDir)->value(QStringLiteral("window/size")).toSize(), QSize(700, 500));
        QVERIFY(!storeIn(fullDir)->value(QStringLiteral("window/maximized")).toBool());
    }

    void unsetFontSizeFollowsApplicationFontChanges() {
        const auto restoreFont =
            qScopeGuard([was = QGuiApplication::font()] { QGuiApplication::setFont(was); });
        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        WindowSettings settings(storeIn(dir), QStringLiteral("offscreen"));
        QSignalSpy spy(&settings, &WindowSettings::windowTextSizeChanged);

        QFont larger = QGuiApplication::font();
        const qreal baseSize = platformPointSize();
        const qreal nextSize = baseSize >= 18.0 ? baseSize - 3.0 : baseSize + 3.0;
        larger.setPointSizeF(nextSize);
        QGuiApplication::setFont(larger);
        QCOMPARE(spy.count(), 1);
        QCOMPARE(settings.windowTextSize(), nextSize);

        // Pixel-sized application fonts have pointSizeF() == -1 and must still resolve cleanly.
        QFont pixelSized = QGuiApplication::font();
        pixelSized.setPixelSize(14);
        QGuiApplication::setFont(pixelSized);
        QVERIFY(settings.windowTextSize() >= 8.0 && settings.windowTextSize() <= 24.0);

        const int countBeforeOverride = spy.count();
        settings.setWindowTextSize(15.0);
        QVERIFY(spy.count() >= countBeforeOverride);
        QFont smaller = QGuiApplication::font();
        smaller.setPointSizeF(10.0);
        QGuiApplication::setFont(smaller);
        QCOMPARE(settings.windowTextSize(), 15.0);
    }

    void appStoreHonorsXdgConfigHome() {
        const QString file = QStringLiteral("tapback/tapback-qt.conf");
        for (const bool mac : {false, true}) {
            QCOMPARE(WindowSettings::fileFor(mac, QStringLiteral("/c"), QStringLiteral("/h")),
                     std::optional<QString>(QStringLiteral("/c/") + file));
            QCOMPARE(WindowSettings::fileFor(mac, QStringLiteral("/c/"), QStringLiteral("/h")),
                     std::optional<QString>(QStringLiteral("/c/") + file));
        }
        for (const char *rel : {"", "relative", "./c"}) {
            QCOMPARE(WindowSettings::fileFor(false, QString::fromLatin1(rel), QStringLiteral("/h")),
                     std::optional<QString>(QStringLiteral("/h/.config/") + file));
            QVERIFY(!WindowSettings::fileFor(true, QString::fromLatin1(rel), QStringLiteral("/h")));
        }

        const QByteArray prev = qgetenv("XDG_CONFIG_HOME");
        const bool hadPrev = qEnvironmentVariableIsSet("XDG_CONFIG_HOME");
        const auto restoreEnv = qScopeGuard([&] {
            if (hadPrev) {
                qputenv("XDG_CONFIG_HOME", prev);
            } else {
                qunsetenv("XDG_CONFIG_HOME");
            }
        });

        QTemporaryDir dir;
        QVERIFY(dir.isValid());
        qputenv("XDG_CONFIG_HOME", dir.path().toUtf8());
        const QString expected = dir.filePath(file);
        {
            const std::unique_ptr<QSettings> store = WindowSettings::appStore();
            QCOMPARE(store->fileName(), expected);
            QCOMPARE(store->format(), QSettings::IniFormat);
            store->setValue(QStringLiteral("ui/sidebarWidth"), 310);
        }
        QVERIFY(QFile::exists(expected));
        QCOMPARE(QSettings(expected, QSettings::IniFormat)
                     .value(QStringLiteral("ui/sidebarWidth"))
                     .toInt(),
                 310);
    }
};

TAPBACK_OFFSCREEN_TEST_MAIN(WindowSettingsTest)
#include "window_settings_test.moc"
