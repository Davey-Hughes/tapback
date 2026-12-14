#pragma once

#include <QByteArray>
#include <QTest>
#include <cstdio>

namespace tapback::testing {

// Refuse to run outside Qt's offscreen QPA plugin so tests never open windows on a live desktop.
inline bool requireOffscreen() {
    const QByteArray platform = qgetenv("QT_QPA_PLATFORM");
    if (platform != "offscreen" && !platform.startsWith("offscreen:")) {
        std::fprintf(stderr,
                     "Refusing to run Qt test without QT_QPA_PLATFORM=offscreen (got '%s')\n",
                     platform.constData());
        return false;
    }
    if (!qEnvironmentVariableIsEmpty("DISPLAY") ||
        !qEnvironmentVariableIsEmpty("WAYLAND_DISPLAY")) {
        std::fprintf(stderr, "Refusing to run Qt test with live DISPLAY or WAYLAND_DISPLAY set\n");
        return false;
    }
    return true;
}

} // namespace tapback::testing

#define TAPBACK_OFFSCREEN_TEST_MAIN(TestObject)                                                    \
    int main(int argc, char *argv[]) {                                                             \
        if (!tapback::testing::requireOffscreen()) {                                               \
            return 1;                                                                              \
        }                                                                                          \
        TESTLIB_SELFCOVERAGE_START(#TestObject)                                                    \
        QT_PREPEND_NAMESPACE(QTest::Internal::callInitMain)<TestObject>();                         \
        QTEST_MAIN_SETUP()                                                                         \
        TestObject tc;                                                                             \
        QTEST_SET_MAIN_SOURCE_PATH                                                                 \
        return QTest::qExec(&tc, argc, argv);                                                      \
    }
