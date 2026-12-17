#include "ffi_session_port.h"
#include "session_bridge.h"
#include "tapback_ffi.hpp"
#include "window_settings.h"

#include <QCommandLineOption>
#include <QCommandLineParser>
#include <QCoreApplication>
#include <QGuiApplication>
#include <QQmlApplicationEngine>
#include <QQuickStyle>
#include <QVariant>

#include <cstdio>
#include <memory>
#include <optional>
#include <string>

int main(int argc, char *argv[]) {
    QGuiApplication app(argc, argv);
    QCoreApplication::setOrganizationName(QStringLiteral("tapback"));
    QCoreApplication::setApplicationName(QStringLiteral("tapback-qt"));
    QCoreApplication::setApplicationVersion(QStringLiteral(TAPBACK_QT_VERSION));

    // Use a non-native Qt Quick Controls style unless overridden: tapback-qt customizes control
    // backgrounds and contentItems, which the native macOS style rejects with runtime warnings.
    if (qEnvironmentVariableIsEmpty("QT_QUICK_CONTROLS_STYLE")) {
        QQuickStyle::setStyle(QStringLiteral("Fusion"));
    }

    QCommandLineParser parser;
    parser.setApplicationDescription(QStringLiteral("iMessage client, on the Mac or over ssh"));
    parser.addHelpOption();
    parser.addVersionOption();

    const QCommandLineOption hostOption(
        QStringLiteral("host"),
        QStringLiteral("The Mac to run imsg on over ssh (alias, user@host, or "
                       "ssh://[user@]host[:port]), in place of [ssh].host"),
        QStringLiteral("HOST"));
    const QCommandLineOption localOption(
        QStringLiteral("local"), QStringLiteral("Run imsg on this machine, setting [ssh] aside"));
    const QCommandLineOption readOnlyOption(
        QStringLiteral("read-only"),
        QStringLiteral("Turn the compose line off, so that nothing can be sent"));
    const QCommandLineOption logOption(
        QStringLiteral("log"),
        QStringLiteral("Append protocol events to FILE: methods, ids, error codes and timings, "
                       "never what a message says or who sent it"),
        QStringLiteral("FILE"));

    parser.addOption(hostOption);
    parser.addOption(localOption);
    parser.addOption(readOnlyOption);
    parser.addOption(logOption);
    parser.process(app);

    if (parser.isSet(hostOption) && parser.isSet(localOption)) {
        std::fprintf(stderr, "tapback-qt: --host and --local cannot be used together\n");
        return 2;
    }

    tapback_ffi::OpenOptions openOptions{
        .host = parser.isSet(hostOption)
                    ? std::optional<std::string>(parser.value(hostOption).toStdString())
                    : std::nullopt,
        .local = parser.isSet(localOption),
        .read_only = parser.isSet(readOnlyOption),
        .log_path = parser.isSet(logOption)
                        ? std::optional<std::string>(parser.value(logOption).toStdString())
                        : std::nullopt,
    };

    WindowSettings settings(WindowSettings::appStore(), QGuiApplication::platformName());
    auto port = std::make_unique<FfiSessionPort>(tapback_ffi::Session::open(openOptions));
    SessionBridge bridge(std::move(port), openOptions.read_only, &settings);

    QQmlApplicationEngine engine;
    QObject::connect(
        &engine, &QQmlApplicationEngine::objectCreationFailed, &app,
        [] { QCoreApplication::exit(1); }, Qt::QueuedConnection);
    QObject::connect(&bridge, &SessionBridge::finished, &app,
                     [](int exitCode) { QCoreApplication::exit(exitCode); });
    QObject::connect(&app, &QCoreApplication::aboutToQuit, &settings, &WindowSettings::keep);
    QObject::connect(&app, &QCoreApplication::aboutToQuit, &bridge, &SessionBridge::quit);

    engine.setInitialProperties({
        {QStringLiteral("bridge"), QVariant::fromValue(&bridge)},
        {QStringLiteral("settings"), QVariant::fromValue(&settings)},
    });
    engine.loadFromModule(QStringLiteral("Tapback"), QStringLiteral("Main"));
    if (engine.rootObjects().isEmpty()) {
        bridge.quit();
        return 1;
    }

    return app.exec();
}
