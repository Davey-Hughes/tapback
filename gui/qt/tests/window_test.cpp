#include "chats_model.h"
#include "ffi_session_port.h"
#include "formatters.h"
#include "messages_model.h"
#include "offscreen_main.h"
#include "overloaded.h"
#include "session_bridge.h"
#include "session_port.h"
#include "tapback_ffi.hpp"
#include "window_settings.h"

#include <QClipboard>
#include <QCoreApplication>
#include <QDir>
#include <QEvent>
#include <QFile>
#include <QFileInfo>
#include <QFont>
#include <QGuiApplication>
#include <QImage>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QKeyEvent>
#include <QMetaObject>
#include <QPalette>
#include <QPoint>
#include <QPointer>
#include <QPointingDevice>
#include <QQmlApplicationEngine>
#include <QQuickItem>
#include <QQuickStyle>
#include <QQuickWindow>
#include <QScopeGuard>
#include <QSettings>
#include <QSignalSpy>
#include <QTemporaryDir>
#include <QTest>
#include <QUrl>
#include <QVariant>
#include <QVariantList>
#include <QVariantMap>
#include <QWheelEvent>
#include <QtMath>

#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <deque>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <vector>

namespace {

class StubSessionPort final : public SessionPort {
public:
    struct RecordedSend {
        QList<QString> searchQueries;
        int clearSearchCount = 0;
        int loadOlderCount = 0;
        QList<QString> sentTexts;
        int sentAttachmentCount = 0;
    };

    void pushEvent(tapback_ffi::Event event) {
        {
            std::lock_guard lock(mutex_);
            if (closed_) {
                return;
            }
            events_.push_back(std::move(event));
        }
        cv_.notify_all();
    }

    void send(tapback_ffi::Action action) override {
        std::lock_guard lock(mutex_);
        std::visit(
            tapback::overloaded{
                [this](const tapback_ffi::Action::kSearchMessages &s) {
                    sent_.searchQueries.append(QString::fromStdString(s.query));
                },
                [this](const tapback_ffi::Action::kClearSearch &) { ++sent_.clearSearchCount; },
                [this](const tapback_ffi::Action::kLoadOlder &) { ++sent_.loadOlderCount; },
                [this](const tapback_ffi::Action::kSendText &t) {
                    sent_.sentTexts.append(QString::fromStdString(t.text));
                },
                [this](const tapback_ffi::Action::kSendAttachment &) {
                    ++sent_.sentAttachmentCount;
                },
                [](const auto &) {},
            },
            action.get_variant());
    }

    RecordedSend recordedSend() const {
        std::lock_guard lock(mutex_);
        return sent_;
    }

    std::optional<tapback_ffi::Event> nextEvent() override {
        std::unique_lock lock(mutex_);
        cv_.wait(lock, [this] { return !events_.empty() || closed_; });
        if (!events_.empty()) {
            auto item = std::move(events_.front());
            events_.pop_front();
            return item;
        }
        return std::nullopt;
    }

    void close() override {
        {
            std::lock_guard lock(mutex_);
            closed_ = true;
        }
        cv_.notify_all();
    }

    AttachmentInspectResult inspectAttachment(const std::string &path) override {
        try {
            return {tapback_ffi::inspect_attachment(path), QString()};
        } catch (const tapback_ffi::ffi_error::Message &err) {
            return {std::nullopt, QString::fromStdString(err.detail)};
        } catch (const tapback_ffi::FfiError &err) {
            return {std::nullopt, QString::fromUtf8(err.what())};
        }
    }

    AttachmentInspectResult saveClipboardImage(const std::vector<uint8_t> &,
                                               const std::string &) override {
        return {std::nullopt, QStringLiteral("clipboard image unavailable")};
    }

    bool handlesMatch(const std::string &a, const std::string &b) const override {
        return tapback_ffi::handles_match(a, b);
    }

    std::optional<std::string> validateDirectHandle(const std::string &raw) const override {
        return tapback_ffi::validate_direct_handle(raw);
    }

private:
    mutable std::mutex mutex_;
    std::condition_variable cv_;
    std::deque<tapback_ffi::Event> events_;
    RecordedSend sent_;
    bool closed_ = false;
};

struct WindowSession {
    QTemporaryDir settingsDir;
    std::unique_ptr<WindowSettings> settings;
    std::unique_ptr<SessionBridge> bridge;
    QQmlApplicationEngine engine;
    QPointer<QQuickWindow> window;

    ~WindowSession() {
        if (bridge) {
            bridge->quit();
        }
    }

    bool openPort(std::unique_ptr<SessionPort> port, bool readOnly = false) {
        if (!settingsDir.isValid()) {
            return false;
        }
        auto store = std::make_unique<QSettings>(
            settingsDir.filePath(QStringLiteral("tapback-qt.conf")), QSettings::IniFormat);
        settings = std::make_unique<WindowSettings>(
            std::move(store), QGuiApplication::platformName(), std::chrono::hours(1));
        bridge = std::make_unique<SessionBridge>(std::move(port), readOnly, settings.get());

        engine.setInitialProperties({
            {QStringLiteral("bridge"), QVariant::fromValue(bridge.get())},
            {QStringLiteral("settings"), QVariant::fromValue(settings.get())},
        });
        engine.loadFromModule(QStringLiteral("Tapback"), QStringLiteral("Main"));
        if (engine.rootObjects().isEmpty()) {
            return false;
        }
        window = qobject_cast<QQuickWindow *>(engine.rootObjects().constFirst());
        if (!window) {
            return false;
        }
        return QTest::qWaitForWindowExposed(window);
    }

    bool open(const tapback_ffi::OpenOptions &options, bool readOnly = false) {
        return openPort(std::make_unique<FfiSessionPort>(tapback_ffi::Session::open(options)),
                        readOnly);
    }
};

tapback_ffi::OpenOptions localOptions() {
    return tapback_ffi::OpenOptions{
        .host = std::nullopt,
        .local = true,
        .read_only = false,
        .log_path = std::nullopt,
    };
}

QQuickItem *findVisualItem(QQuickItem *root, const QString &objectName) {
    if (!root) {
        return nullptr;
    }
    if (root->objectName() == objectName) {
        return root;
    }
    for (QQuickItem *child : root->childItems()) {
        if (QQuickItem *found = findVisualItem(child, objectName)) {
            return found;
        }
    }
    return nullptr;
}

QQuickItem *findItem(QObject *root, const QString &objectName) {
    if (!root) {
        return nullptr;
    }
    if (auto *win = qobject_cast<QQuickWindow *>(root)) {
        if (QQuickItem *found = findVisualItem(win->contentItem(), objectName)) {
            return found;
        }
    } else if (auto *item = qobject_cast<QQuickItem *>(root)) {
        if (QQuickItem *found = findVisualItem(item, objectName)) {
            return found;
        }
    }
    return root->findChild<QQuickItem *>(objectName);
}

QQuickItem *findAvatarBadge(QQuickItem *root) {
    if (!root) {
        return nullptr;
    }
    if (root->property("initials").isValid() && root->property("badgeColor").isValid()) {
        return root;
    }
    for (QQuickItem *child : root->childItems()) {
        if (QQuickItem *found = findAvatarBadge(child)) {
            return found;
        }
    }
    return nullptr;
}

QQuickItem *findChildWithText(QQuickItem *root, const QString &text) {
    if (!root) {
        return nullptr;
    }
    const QVariant textProp = root->property("text");
    if (textProp.isValid() && textProp.toString() == text) {
        return root;
    }
    for (QQuickItem *child : root->childItems()) {
        if (QQuickItem *found = findChildWithText(child, text)) {
            return found;
        }
    }
    return nullptr;
}

void clickItem(QQuickWindow *window, QQuickItem *item) {
    QVERIFY(window != nullptr);
    QVERIFY(item != nullptr);
    QPointer<QQuickItem> target(item);
    QTRY_VERIFY(target && target->isVisible() && target->width() > 0.0 && target->height() > 0.0);
    const QPoint center =
        target->mapToScene(QPointF(target->width() / 2.0, target->height() / 2.0)).toPoint();
    QTest::mouseClick(window, Qt::LeftButton, Qt::NoModifier, center);
}

void typeText(QQuickWindow *window, const QString &text) {
    for (const QChar ch : text) {
        const Qt::Key key = (ch == QLatin1Char('\n'))
                                ? Qt::Key_Return
                                : static_cast<Qt::Key>(ch.toUpper().unicode());
        const Qt::KeyboardModifiers mods = ch.isUpper() ? Qt::ShiftModifier : Qt::NoModifier;
        QKeyEvent press(QEvent::KeyPress, key, mods, QString(ch));
        QKeyEvent release(QEvent::KeyRelease, key, mods, QString(ch));
        QCoreApplication::sendEvent(window, &press);
        QCoreApplication::sendEvent(window, &release);
    }
}

bool openFirstChatAndWait(WindowSession &session, int expectedCount, int expectedChats = 3) {
    if (!QTest::qWaitFor([&] {
            return session.bridge->chats()->count() == expectedChats &&
                   findItem(session.window, QStringLiteral("chatRow_1")) != nullptr;
        })) {
        return false;
    }
    QQuickItem *chatRow = findItem(session.window, QStringLiteral("chatRow_1"));
    if (!QTest::qWaitFor([&] {
            return chatRow->isVisible() && chatRow->width() > 0.0 && chatRow->height() > 0.0;
        })) {
        return false;
    }
    const QPoint center =
        chatRow->mapToScene(QPointF(chatRow->width() / 2.0, chatRow->height() / 2.0)).toPoint();
    QTest::mouseClick(session.window, Qt::LeftButton, Qt::NoModifier, center);
    return QTest::qWaitFor([&] {
        return session.bridge->hasActiveChat() && session.bridge->activeChatId() == 1 &&
               session.bridge->messages()->count() == expectedCount;
    });
}

int topVisibleIndex(QQuickItem *listView) {
    if (!listView) {
        return -1;
    }
    const qreal contentX = listView->property("contentX").toReal();
    const qreal contentY = listView->property("contentY").toReal();
    int idx = -1;
    QMetaObject::invokeMethod(listView, "indexAt", Q_RETURN_ARG(int, idx),
                              Q_ARG(qreal, contentX + 16.0), Q_ARG(qreal, contentY + 8.0));
    return idx;
}

bool readJsonObject(const QString &path, QJsonObject *out) {
    QFile file(path);
    if (!file.open(QIODevice::ReadOnly)) {
        return false;
    }
    const QJsonDocument doc = QJsonDocument::fromJson(file.readAll());
    if (!doc.isObject()) {
        return false;
    }
    *out = doc.object();
    return true;
}

bool writeJsonObject(const QString &path, const QJsonObject &root) {
    QFile outFile(path);
    if (!outFile.open(QIODevice::WriteOnly | QIODevice::Truncate)) {
        return false;
    }
    const QByteArray bytes = QJsonDocument(root).toJson(QJsonDocument::Indented);
    return outFile.write(bytes) == bytes.size();
}

class ScopedFakeImsgEnv {
public:
    Q_DISABLE_COPY_MOVE(ScopedFakeImsgEnv)

    explicit ScopedFakeImsgEnv(const QString &scriptPath)
        : saved_(qgetenv("TAPBACK_FAKE_IMSG_SCRIPT")) {
        qputenv("TAPBACK_FAKE_IMSG_SCRIPT", scriptPath.toUtf8());
    }

    ~ScopedFakeImsgEnv() {
        if (saved_.isEmpty()) {
            qunsetenv("TAPBACK_FAKE_IMSG_SCRIPT");
        } else {
            qputenv("TAPBACK_FAKE_IMSG_SCRIPT", saved_);
        }
    }

private:
    QByteArray saved_;
};

bool writeScrollScript(const QString &baseScriptPath, const QString &outScriptPath) {
    QJsonObject root;
    if (!readJsonObject(baseScriptPath, &root)) {
        return false;
    }
    QJsonObject replies = root.value(QStringLiteral("replies")).toObject();
    QJsonObject chatsList = replies.value(QStringLiteral("chats.list")).toObject();
    QJsonArray chats = chatsList.value(QStringLiteral("chats")).toArray();
    if (chats.isEmpty()) {
        return false;
    }
    // Keep only chat 1 so background PrefetchChats never consumes once.messages.history entries.
    chatsList.insert(QStringLiteral("chats"), QJsonArray{chats.first()});
    replies.insert(QStringLiteral("chats.list"), chatsList);
    root.insert(QStringLiteral("replies"), replies);

    QJsonObject once = root.value(QStringLiteral("once")).toObject();
    QJsonArray historyQueue = once.value(QStringLiteral("messages.history")).toArray();
    if (historyQueue.isEmpty()) {
        return false;
    }

    // Build a full 50-message second page (ids 4..53) so hasOlder stays true after the first
    // loadOlder(), then answer the second loadOlder() with an empty page plus a live incoming
    // message notification while scrolled up.
    QJsonArray secondPage;
    for (int id = 53; id >= 4; --id) {
        const bool fromMe = (id % 2 == 0);
        QJsonObject msg{
            {QStringLiteral("id"), id},
            {QStringLiteral("chat_id"), 1},
            {QStringLiteral("guid"), QStringLiteral("MSG-P%1").arg(id, 3, 10, QLatin1Char('0'))},
            {QStringLiteral("sender"),
             fromMe ? QStringLiteral("+15555550100") : QStringLiteral("+15555550101")},
            {QStringLiteral("is_from_me"), fromMe},
            {QStringLiteral("is_read"), true},
            {QStringLiteral("text"), QStringLiteral("Paged message %1").arg(id)},
            {QStringLiteral("created_at"),
             QStringLiteral("2026-12-07T12:%1:00.000Z").arg(53 - id, 2, 10, QLatin1Char('0'))},
            {QStringLiteral("attachments"), QJsonArray{}},
            {QStringLiteral("reactions"), QJsonArray{}},
        };
        if (!fromMe) {
            msg.insert(QStringLiteral("sender_name"), QStringLiteral("Alex Example"));
        }
        secondPage.append(msg);
    }

    historyQueue.append(QJsonObject{
        {QStringLiteral("result"), QJsonObject{{QStringLiteral("messages"), secondPage}}},
    });
    historyQueue.append(QJsonObject{
        {QStringLiteral("result"), QJsonObject{{QStringLiteral("messages"), QJsonArray{}}}},
        {QStringLiteral("notify"),
         QJsonArray{QJsonObject{
             {QStringLiteral("jsonrpc"), QStringLiteral("2.0")},
             {QStringLiteral("method"), QStringLiteral("message")},
             {QStringLiteral("params"),
              QJsonObject{
                  {QStringLiteral("subscription"), 1},
                  {QStringLiteral("message"),
                   QJsonObject{
                       {QStringLiteral("id"), 901},
                       {QStringLiteral("chat_id"), 1},
                       {QStringLiteral("guid"), QStringLiteral("MSG-0901")},
                       {QStringLiteral("sender"), QStringLiteral("+15555550101")},
                       {QStringLiteral("sender_name"), QStringLiteral("Alex Example")},
                       {QStringLiteral("is_from_me"), false},
                       {QStringLiteral("is_read"), false},
                       {QStringLiteral("text"), QStringLiteral("Live message while scrolled up")},
                       {QStringLiteral("created_at"), QStringLiteral("2026-12-09T12:36:00.000Z")},
                       {QStringLiteral("attachments"), QJsonArray{}},
                       {QStringLiteral("reactions"), QJsonArray{}},
                   }},
              }},
         }}},
    });
    once.insert(QStringLiteral("messages.history"), historyQueue);
    root.insert(QStringLiteral("once"), once);

    return writeJsonObject(outScriptPath, root);
}

bool writeSearchJumpScript(const QString &baseScriptPath, const QString &outScriptPath) {
    QJsonObject root;
    if (!readJsonObject(baseScriptPath, &root)) {
        return false;
    }

    QJsonObject replies = root.value(QStringLiteral("replies")).toObject();
    QJsonObject status = replies.value(QStringLiteral("status")).toObject();
    QJsonArray methods = status.value(QStringLiteral("methods")).toArray();
    methods.append(QStringLiteral("messages.after"));
    status.insert(QStringLiteral("methods"), methods);
    replies.insert(QStringLiteral("status"), status);

    QJsonObject hit10{
        {QStringLiteral("id"), 10},
        {QStringLiteral("chat_id"), 1},
        {QStringLiteral("guid"), QStringLiteral("MSG-A010")},
        {QStringLiteral("sender"), QStringLiteral("+15555550100")},
        {QStringLiteral("is_from_me"), true},
        {QStringLiteral("is_read"), true},
        {QStringLiteral("text"), QStringLiteral("Archived message 10")},
        {QStringLiteral("created_at"), QStringLiteral("2026-12-07T12:09:00.000Z")},
        {QStringLiteral("attachments"), QJsonArray{}},
        {QStringLiteral("reactions"), QJsonArray{}},
    };
    QJsonObject hit14{
        {QStringLiteral("id"), 14},
        {QStringLiteral("chat_id"), 1},
        {QStringLiteral("guid"), QStringLiteral("MSG-A014")},
        {QStringLiteral("sender"), QStringLiteral("+15555550100")},
        {QStringLiteral("is_from_me"), true},
        {QStringLiteral("is_read"), true},
        {QStringLiteral("text"), QStringLiteral("Archived message 14")},
        {QStringLiteral("created_at"), QStringLiteral("2026-12-07T12:13:00.000Z")},
        {QStringLiteral("attachments"), QJsonArray{}},
        {QStringLiteral("reactions"), QJsonArray{}},
    };
    replies.insert(QStringLiteral("messages.search"),
                   QJsonObject{{QStringLiteral("messages"), QJsonArray{hit10, hit14}}});

    // Keep has_more true so OpenChatAt's forward context probe leaves hasNewer active until
    // Jump to latest runs.
    QJsonObject afterMsg21{
        {QStringLiteral("id"), 21},
        {QStringLiteral("chat_id"), 1},
        {QStringLiteral("guid"), QStringLiteral("MSG-A021")},
        {QStringLiteral("sender"), QStringLiteral("+15555550101")},
        {QStringLiteral("sender_name"), QStringLiteral("Alex Example")},
        {QStringLiteral("is_from_me"), false},
        {QStringLiteral("is_read"), true},
        {QStringLiteral("text"), QStringLiteral("Archived message 21")},
        {QStringLiteral("created_at"), QStringLiteral("2026-12-07T12:20:00.000Z")},
        {QStringLiteral("attachments"), QJsonArray{}},
        {QStringLiteral("reactions"), QJsonArray{}},
    };
    replies.insert(QStringLiteral("messages.after"),
                   QJsonObject{
                       {QStringLiteral("messages"), QJsonArray{afterMsg21}},
                       {QStringLiteral("next_rowid"), 21},
                       {QStringLiteral("has_more"), true},
                   });

    root.insert(QStringLiteral("replies"), replies);
    return writeJsonObject(outScriptPath, root);
}

bool writeDirectChatScript(const QString &baseScriptPath, const QString &outScriptPath) {
    QJsonObject root;
    if (!readJsonObject(baseScriptPath, &root)) {
        return false;
    }

    QJsonObject replies = root.value(QStringLiteral("replies")).toObject();
    QJsonObject initialChatsList = replies.value(QStringLiteral("chats.list")).toObject();
    QJsonArray existingChats = initialChatsList.value(QStringLiteral("chats")).toArray();

    QJsonObject newChatMeta{
        {QStringLiteral("id"), 42},
        {QStringLiteral("guid"), QStringLiteral("iMessage;-;+15555550199")},
        {QStringLiteral("name"), QStringLiteral("+15555550199")},
        {QStringLiteral("identifier"), QStringLiteral("+15555550199")},
        {QStringLiteral("service"), QStringLiteral("iMessage")},
        {QStringLiteral("last_message_at"), QStringLiteral("2026-12-09T12:40:00.000Z")},
        {QStringLiteral("is_group"), false},
        {QStringLiteral("participants"), QJsonArray{QStringLiteral("+15555550199")}},
    };
    QJsonObject newChatRow = newChatMeta;
    newChatRow.insert(QStringLiteral("unread_count"), 0);

    QJsonArray refreshedChats{newChatRow};
    for (const QJsonValue &chat : existingChats) {
        refreshedChats.append(chat);
    }

    QJsonObject once = root.value(QStringLiteral("once")).toObject();
    once.insert(QStringLiteral("chats.list"),
                QJsonArray{QJsonObject{{QStringLiteral("result"), initialChatsList}}});
    // Answer any chat 42 messages.history load with the newly sent message rather than chat 1's
    // archived fixture.
    once.insert(QStringLiteral("messages.history"), QJsonArray{});

    QJsonObject sentMsg{
        {QStringLiteral("id"), 950},
        {QStringLiteral("chat_id"), 42},
        {QStringLiteral("guid"), QStringLiteral("MSG-0950")},
        {QStringLiteral("sender"), QStringLiteral("+15555550100")},
        {QStringLiteral("is_from_me"), true},
        {QStringLiteral("is_read"), true},
        {QStringLiteral("text"), QStringLiteral("Hello new contact")},
        {QStringLiteral("created_at"), QStringLiteral("2026-12-09T12:40:00.000Z")},
        {QStringLiteral("attachments"), QJsonArray{}},
        {QStringLiteral("reactions"), QJsonArray{}},
    };
    QJsonObject notifyMsg = sentMsg;
    notifyMsg.insert(QStringLiteral("text"), QStringLiteral("$LAST_TEXT"));

    once.insert(
        QStringLiteral("send"),
        QJsonArray{QJsonObject{
            {QStringLiteral("result"),
             QJsonObject{
                 {QStringLiteral("ok"), true},
                 {QStringLiteral("id"), 950},
                 {QStringLiteral("guid"), QStringLiteral("MSG-0950")},
                 {QStringLiteral("chat_guid"), QStringLiteral("iMessage;-;+15555550199")},
             }},
            {QStringLiteral("notify"), QJsonArray{QJsonObject{
                                           {QStringLiteral("jsonrpc"), QStringLiteral("2.0")},
                                           {QStringLiteral("method"), QStringLiteral("message")},
                                           {QStringLiteral("params"),
                                            QJsonObject{
                                                {QStringLiteral("subscription"), 1},
                                                {QStringLiteral("message"), notifyMsg},
                                            }},
                                       }}},
        }});

    replies.insert(QStringLiteral("chats.list"),
                   QJsonObject{{QStringLiteral("chats"), refreshedChats}});
    replies.insert(QStringLiteral("chats.get"), newChatMeta);
    replies.insert(QStringLiteral("messages.history"),
                   QJsonObject{{QStringLiteral("messages"), QJsonArray{sentMsg}}});

    root.insert(QStringLiteral("replies"), replies);
    root.insert(QStringLiteral("once"), once);
    return writeJsonObject(outScriptPath, root);
}

bool writeAttachmentRetryScript(const QString &baseScriptPath, const QString &outScriptPath) {
    QJsonObject root;
    if (!readJsonObject(baseScriptPath, &root)) {
        return false;
    }

    QJsonObject once = root.value(QStringLiteral("once")).toObject();
    once.insert(QStringLiteral("send"),
                QJsonArray{QJsonObject{
                    {QStringLiteral("error"),
                     QJsonObject{
                         {QStringLiteral("code"), -32001},
                         {QStringLiteral("message"), QStringLiteral("Send failed")},
                         {QStringLiteral("data"),
                          QJsonObject{
                              {QStringLiteral("retry_safe"), true},
                              {QStringLiteral("disposition"), QStringLiteral("not_started")},
                          }},
                     }},
                }});
    root.insert(QStringLiteral("once"), once);
    return writeJsonObject(outScriptPath, root);
}

} // namespace

class WindowTest : public QObject {
    Q_OBJECT

private slots:
    void initTestCase() {
        QQuickStyle::setStyle(QStringLiteral("Fusion"));
        QCOMPARE(QQuickStyle::name(), QStringLiteral("Fusion"));
    }

    void loadsChatsFiltersKnownAndOpensConversation() {
        WindowSession session;
        QVERIFY(session.open(localOptions()));

        QTRY_VERIFY(session.bridge->linkConnected());
        QTRY_COMPARE(session.bridge->chats()->count(), 3);

        QQuickItem *chatListView = findItem(session.window, QStringLiteral("chatListView"));
        QVERIFY(chatListView != nullptr);
        QCOMPARE(chatListView->property("count").toInt(), 3);

        QQuickItem *chatRow1 = nullptr;
        QQuickItem *chatRow2 = nullptr;
        QQuickItem *chatRow3 = nullptr;
        QTRY_VERIFY((chatRow1 = findItem(session.window, QStringLiteral("chatRow_1"))) != nullptr &&
                    (chatRow2 = findItem(session.window, QStringLiteral("chatRow_2"))) != nullptr &&
                    (chatRow3 = findItem(session.window, QStringLiteral("chatRow_3"))) != nullptr);

        QQuickItem *avatar1 = findAvatarBadge(chatRow1);
        QQuickItem *avatar2 = findAvatarBadge(chatRow2);
        QQuickItem *preview1 = findItem(chatRow1, QStringLiteral("chatPreviewLabel"));
        QVERIFY(avatar1 != nullptr && avatar2 != nullptr && preview1 != nullptr);
        QCOMPARE(avatar1->property("initials").toString(), QStringLiteral("AE"));
        QCOMPARE(avatar2->property("initials").toString(), QStringLiteral("WP"));
        QVERIFY(findChildWithText(avatar1, QStringLiteral("AE")) != nullptr);
        QVERIFY(findChildWithText(avatar2, QStringLiteral("WP")) != nullptr);

        QQuickItem *unread1 = findItem(chatRow1, QStringLiteral("unreadDot"));
        QQuickItem *unread2 = findItem(chatRow2, QStringLiteral("unreadDot"));
        QVERIFY(unread1 != nullptr && unread2 != nullptr);
        QVERIFY(unread1->isVisible());
        QVERIFY(!unread2->isVisible());

        // Toggling "Known" drops the unknown handle (chat 3) and stays synced when toggled via
        // bridge or Action after a manual click.
        QQuickItem *knownButton = findItem(session.window, QStringLiteral("knownFilterButton"));
        QObject *knownAction =
            session.window->findChild<QObject *>(QStringLiteral("knownContactsAction"));
        QVERIFY(knownButton != nullptr && knownAction != nullptr);
        clickItem(session.window, knownButton);
        QTRY_VERIFY(session.bridge->knownContactsOnly());
        QVERIFY(knownButton->property("checked").toBool());
        QVERIFY(knownAction->property("checked").toBool());
        QTRY_COMPARE(session.bridge->chats()->count(), 2);
        QCOMPARE(session.bridge->chats()->rowForChatId(3), -1);

        session.bridge->setKnownContactsOnly(false);
        QTRY_VERIFY(!session.bridge->knownContactsOnly());
        QTRY_VERIFY(!knownButton->property("checked").toBool());
        QTRY_VERIFY(!knownAction->property("checked").toBool());
        QTRY_COMPARE(session.bridge->chats()->count(), 3);

        QVERIFY(QMetaObject::invokeMethod(knownAction, "trigger"));
        QTRY_VERIFY(session.bridge->knownContactsOnly());
        QTRY_VERIFY(knownButton->property("checked").toBool());
        QTRY_COMPARE(session.bridge->chats()->count(), 2);
        QCOMPARE(session.bridge->chats()->rowForChatId(3), -1);

        // Clicking chat 1 opens the conversation and renders bubbles, time header, quote,
        // reactions, and delivery receipt without per-message timestamp footers.
        chatRow1 = nullptr;
        QTRY_VERIFY((chatRow1 = findItem(session.window, QStringLiteral("chatRow_1"))) != nullptr);
        clickItem(session.window, chatRow1);
        QTRY_VERIFY(session.bridge->hasActiveChat());
        QCOMPARE(session.bridge->activeChatId(), qint64(1));
        QCOMPARE(session.bridge->activeTitle(), QStringLiteral("Alex Example"));
        QTRY_COMPARE(session.bridge->messages()->count(), 50);

        QQuickItem *titleLabel = findItem(session.window, QStringLiteral("conversationTitleLabel"));
        QVERIFY(titleLabel != nullptr);
        QCOMPARE(titleLabel->property("text").toString(), QStringLiteral("Alex Example"));

        QQuickItem *bubble101 = nullptr;
        QQuickItem *bubble102 = nullptr;
        QQuickItem *bubble103 = nullptr;
        QTRY_VERIFY(
            (bubble101 = findItem(session.window, QStringLiteral("messageBubble_row_101"))) !=
                nullptr &&
            (bubble102 = findItem(session.window, QStringLiteral("messageBubble_row_102"))) !=
                nullptr &&
            (bubble103 = findItem(session.window, QStringLiteral("messageBubble_row_103"))) !=
                nullptr);

        QQuickItem *timeHeader102 = findItem(bubble102, QStringLiteral("timeHeaderLabel"));
        QVERIFY(timeHeader102 != nullptr);
        QTRY_VERIFY(timeHeader102->isVisible());
        QVERIFY(!timeHeader102->property("text").toString().isEmpty());

        QQuickItem *footer101 = findItem(bubble101, QStringLiteral("footerRow"));
        QVERIFY(footer101 != nullptr);
        QVERIFY(!footer101->isVisible());

        QQuickItem *reactionLabel = findItem(bubble102, QStringLiteral("reactionLabel"));
        QVERIFY(reactionLabel != nullptr);
        QCOMPARE(reactionLabel->property("text").toString(), QStringLiteral("👍"));

        QQuickItem *deliveryLabel = findItem(bubble102, QStringLiteral("deliveryLabel"));
        QVERIFY(deliveryLabel != nullptr);
        QTRY_COMPARE(deliveryLabel->property("text").toString(), QStringLiteral("Delivered"));

        QQuickItem *replyLabel = findItem(bubble103, QStringLiteral("replyQuoteLabel"));
        QVERIFY(replyLabel != nullptr);
        QVERIFY(replyLabel->isVisible());
        QCOMPARE(replyLabel->property("text").toString(), QStringLiteral("Yes, noon works."));

        QQuickItem *body103 = findItem(bubble103, QStringLiteral("bodyTextEdit"));
        QVERIFY(body103 != nullptr);
        QCOMPARE(body103->property("text").toString(), QStringLiteral("Here is the menu (edited)"));
    }

    void loadsInlinePhotoDespiteConfigInlineFalse() {
        // Clear any prior cached preview so this test proves sips conversion runs even with
        // `[photos].inline = false` in config.toml.
        const QString cacheHome = qEnvironmentVariable("XDG_CACHE_HOME");
        if (!cacheHome.isEmpty()) {
            QFile::remove(
                QDir(cacheHome).filePath(QStringLiteral("tapback/previews/MSG-0003-0.jpg")));
        }

        WindowSession session;
        QVERIFY(session.open(localOptions()));
        QVERIFY(openFirstChatAndWait(session, 50));

        const MessagesModel *model = session.bridge->messages();
        const QModelIndex lastIdx = model->index(49, 0);
        QTRY_VERIFY([&] {
            const QVariantList atts = lastIdx.data(MessagesModel::AttachmentsRole).toList();
            if (atts.size() != 1) {
                return false;
            }
            return atts[0].toMap().value(QStringLiteral("previewState")).toString() ==
                   QStringLiteral("ready");
        }());

        const QVariantMap attMap = lastIdx.data(MessagesModel::AttachmentsRole).toList()[0].toMap();
        const QUrl previewUrl = attMap.value(QStringLiteral("previewUrl")).toUrl();
        QVERIFY(previewUrl.isLocalFile());
        QVERIFY(previewUrl.toLocalFile().endsWith(QStringLiteral("MSG-0003-0.jpg")));

        QQuickItem *bubble103 = nullptr;
        QQuickItem *previewImg = nullptr;
        QTRY_VERIFY((bubble103 = findItem(session.window,
                                          QStringLiteral("messageBubble_row_103"))) != nullptr &&
                    (previewImg = findItem(bubble103, QStringLiteral("attachmentPreviewImage"))) !=
                        nullptr);
        QTRY_VERIFY(previewImg->isVisible());
        // QQuickImageBase::Ready == 1
        QTRY_COMPARE(previewImg->property("status").toInt(), 1);
        QVERIFY(previewImg->property("implicitWidth").toReal() > 0.0);

        QTRY_VERIFY(session.bridge->atBottom());
        clickItem(session.window, previewImg);
        QTRY_COMPARE(session.bridge->activityText(), QStringLiteral("Opened IMG_0001.heic"));

        QQuickItem *statusBar = findItem(session.window, QStringLiteral("statusBar"));
        QQuickItem *activityLabel = findItem(session.window, QStringLiteral("activityTextLabel"));
        QVERIFY(statusBar != nullptr && activityLabel != nullptr);
        QTRY_VERIFY(statusBar->isVisible());
        QCOMPARE(activityLabel->property("text").toString(),
                 QStringLiteral("Opened IMG_0001.heic"));
    }

    void scrollAndLoadOlder() {
        QTemporaryDir scriptDir;
        QVERIFY(scriptDir.isValid());
        const QString baseScript = qEnvironmentVariable("TAPBACK_FAKE_IMSG_SCRIPT");
        const QString scrollScript = scriptDir.filePath(QStringLiteral("scroll_session.json"));
        QVERIFY(writeScrollScript(baseScript, scrollScript));
        ScopedFakeImsgEnv env(scrollScript);

        WindowSession session;
        QVERIFY(session.open(localOptions()));
        QVERIFY(openFirstChatAndWait(session, 50, 1));

        QTRY_VERIFY(session.bridge->hasOlder());
        QTRY_VERIFY(session.bridge->atBottom());

        QQuickItem *listView = findItem(session.window, QStringLiteral("messageListView"));
        QVERIFY(listView != nullptr);
        QVERIFY(findItem(session.window, QStringLiteral("loadOlderBanner")) == nullptr);
        QQuickItem *headerItem = listView->property("headerItem").value<QQuickItem *>();
        QVERIFY(headerItem != nullptr);
        QQuickItem *loadOlderBtn = findItem(headerItem, QStringLiteral("loadOlderButton"));
        QVERIFY(loadOlderBtn != nullptr);
        QTRY_VERIFY(loadOlderBtn->isVisible());
        QTRY_VERIFY(listView->property("contentHeight").toReal() >
                    listView->property("height").toReal());
        QTRY_VERIFY(session.bridge->atBottom());
        QTRY_VERIFY(listView->property("atYEnd").toBool());
        QTRY_VERIFY(!listView->property("atYBeginning").toBool());

        // 1. Scroll partway up via wheel event into unrealized delegates without hitting
        //    atYBeginning and verify the viewport does not snap back to the bottom.
        const QPointF viewCenter =
            listView->mapToScene(QPointF(listView->width() / 2.0, listView->height() / 2.0));
        QWheelEvent wheelUp(viewCenter, session.window->mapToGlobal(viewCenter), QPoint(0, 0),
                            QPoint(0, 240), Qt::NoButton, Qt::NoModifier, Qt::NoScrollPhase, false);
        QCoreApplication::sendEvent(session.window, &wheelUp);
        QTRY_VERIFY(!session.bridge->atBottom());
        QVERIFY(!listView->property("atYEnd").toBool());
        QVERIFY(!listView->property("atYBeginning").toBool());
        QTest::qWait(100);
        QVERIFY(!session.bridge->atBottom());
        QVERIFY(!listView->property("atYEnd").toBool());

        // Also test scrolling further up into unrealized delegates via ScrollBar click.
        QQuickItem *scrollBar = findItem(listView, QStringLiteral("messageScrollBar"));
        if (scrollBar && scrollBar->isVisible() && scrollBar->width() > 0.0) {
            const qreal beforeBarY = listView->property("contentY").toReal();
            const QPoint barMid =
                scrollBar->mapToScene(QPointF(scrollBar->width() / 2.0, scrollBar->height() * 0.6))
                    .toPoint();
            QTest::mouseClick(session.window, Qt::LeftButton, Qt::NoModifier, barMid);
            QTRY_VERIFY(listView->property("contentY").toReal() < beforeBarY);
            QTest::qWait(100);
            QVERIFY(!session.bridge->atBottom());
            QVERIFY(!listView->property("atYEnd").toBool());
        }

        // 2. Scroll to top to trigger loadOlder() and prepend 50 older messages without
        //    resetting scroll to the bottom.
        QVERIFY(QMetaObject::invokeMethod(listView, "positionViewAtIndex", Q_ARG(int, 0),
                                          Q_ARG(int, 0)));
        QTRY_COMPARE(session.bridge->messages()->count(), 100);
        QVERIFY(session.bridge->hasOlder());

        QVERIFY(!session.bridge->atBottom());
        QVERIFY(!listView->property("atYEnd").toBool());
        QVERIFY(!listView->property("atYBeginning").toBool());

        const int prependedTopIdx = topVisibleIndex(listView);
        QVERIFY2(
            prependedTopIdx >= 49 && prependedTopIdx <= 51,
            qPrintable(
                QStringLiteral("expected topVisibleIdx near 50, got %1").arg(prependedTopIdx)));
        const qreal anchoredContentY = listView->property("contentY").toReal();

        // 3. Deliver a live incoming message while scrolled up and verify the viewport stays
        //    anchored at the same position without snapping to the bottom.
        session.bridge->loadOlder();
        QTRY_COMPARE(session.bridge->messages()->count(), 101);
        QTRY_VERIFY(!session.bridge->hasOlder());
        QTRY_VERIFY(!loadOlderBtn->isVisible());
        QTest::qWait(100);

        QVERIFY(!session.bridge->atBottom());
        QVERIFY(!listView->property("atYEnd").toBool());
        QVERIFY2(qAbs(listView->property("contentY").toReal() - anchoredContentY) < 1.0,
                 qPrintable(QStringLiteral("expected contentY ~%1, got %2")
                                .arg(anchoredContentY)
                                .arg(listView->property("contentY").toReal())));
        QCOMPARE(topVisibleIndex(listView), prependedTopIdx);

        const QModelIndex liveIdx = session.bridge->messages()->index(100, 0);
        QCOMPARE(liveIdx.data(MessagesModel::MessageIdRole).toLongLong(), qint64(901));
        QCOMPARE(liveIdx.data(MessagesModel::BodyTextRole).toString(),
                 QStringLiteral("Live message while scrolled up"));
    }

    void sendTextFailedSendAndRetry() {
        WindowSession session;
        QVERIFY(session.open(localOptions()));
        QVERIFY(openFirstChatAndWait(session, 50));
        QTRY_VERIFY(session.bridge->canSend());

        QQuickItem *composePill = findItem(session.window, QStringLiteral("composePill"));
        QQuickItem *attachBtn = findItem(session.window, QStringLiteral("attachButton"));
        QQuickItem *sendBtn = findItem(session.window, QStringLiteral("sendButton"));
        QQuickItem *composeScroll = findItem(session.window, QStringLiteral("composeScrollView"));
        QQuickItem *composeArea = findItem(session.window, QStringLiteral("composeTextArea"));
        QVERIFY(composePill != nullptr && attachBtn != nullptr && sendBtn != nullptr &&
                composeScroll != nullptr && composeArea != nullptr);
        QVERIFY(composePill->property("radius").toReal() >= 18.0);
        QCOMPARE(attachBtn->width(), attachBtn->height());
        QCOMPARE(sendBtn->width(), sendBtn->height());
        QVERIFY(!sendBtn->isEnabled());
        clickItem(session.window, composeArea);
        QTRY_VERIFY(composeArea->property("activeFocus").toBool());

        // 1. Successful send settles to stored message row 900, and long drafts wrap inside
        //    ScrollView rather than scrolling horizontally.
        const QString wrappedDraft = QStringLiteral(
            "hello from window test with enough words to wrap across multiple lines inside the "
            "compose area without overflowing horizontally");
        typeText(session.window, wrappedDraft);
        QTRY_VERIFY(composeArea->property("lineCount").toInt() > 1);
        QVERIFY(sendBtn->isEnabled());
        QVERIFY(composeArea->width() <= composeScroll->width());
        QCOMPARE(session.bridge->draftText(), wrappedDraft);
        QTest::keyClick(session.window, Qt::Key_Return);

        QTRY_COMPARE(session.bridge->messages()->count(), 51);
        QVERIFY(composeArea->property("text").toString().isEmpty());
        QTRY_VERIFY([&] {
            const QModelIndex idx = session.bridge->messages()->index(50, 0);
            return !idx.data(MessagesModel::MessageKeyKindRole).toBool() &&
                   idx.data(MessagesModel::MessageIdRole).toLongLong() == 900 &&
                   !idx.data(MessagesModel::HasSendStateRole).toBool() &&
                   idx.data(MessagesModel::BodyTextRole).toString() == wrappedDraft;
        }());

        // 2. Shift+Enter inserts a newline without sending; Enter then triggers scripted -32001.
        typeText(session.window, QStringLiteral("first line"));
        QTest::keyClick(session.window, Qt::Key_Return, Qt::ShiftModifier);
        typeText(session.window, QStringLiteral("second line"));
        QCOMPARE(session.bridge->draftText(), QStringLiteral("first line\nsecond line"));
        QCOMPARE(session.bridge->messages()->count(), 51);

        QTest::keyClick(session.window, Qt::Key_Return);
        QTRY_COMPARE(session.bridge->messages()->count(), 52);

        const QModelIndex failedIdx = session.bridge->messages()->index(51, 0);
        QTRY_VERIFY(failedIdx.data(MessagesModel::MessageKeyKindRole).toBool() &&
                    failedIdx.data(MessagesModel::CanRetryRole).toBool() &&
                    failedIdx.data(MessagesModel::SendFailedRole).toBool());
        QCOMPARE(failedIdx.data(MessagesModel::SendStateTextRole).toString(),
                 QStringLiteral("Not sent"));

        const qint64 localId = failedIdx.data(MessagesModel::MessageIdRole).toLongLong();
        QQuickItem *failedBubble = nullptr;
        QQuickItem *retryBtn = nullptr;
        QTRY_VERIFY((failedBubble = findItem(
                         session.window, QStringLiteral("messageBubble_local_%1").arg(localId))) !=
                        nullptr &&
                    (retryBtn = findItem(failedBubble, QStringLiteral("retryButton"))) != nullptr);
        QQuickItem *failedTail = findItem(failedBubble, QStringLiteral("bubbleTail"));
        QVERIFY(failedTail != nullptr);
        QVERIFY(!failedTail->isVisible());
        QQuickItem *listView = findItem(session.window, QStringLiteral("messageListView"));
        QVERIFY(listView != nullptr);
        QTRY_VERIFY(retryBtn->isVisible());
        QTRY_VERIFY(session.bridge->atBottom());
        QTRY_VERIFY(retryBtn->mapToScene(QPointF(0.0, 0.0)).y() >=
                        listView->mapToScene(QPointF(0.0, 0.0)).y() &&
                    retryBtn->mapToScene(QPointF(0.0, retryBtn->height())).y() <=
                        listView->mapToScene(QPointF(0.0, listView->height())).y() + 0.5);

        // 3. Type "new draft", click Edit / Retry, and verify draft appends without auto-sending.
        clickItem(session.window, composeArea);
        typeText(session.window, QStringLiteral("new draft"));
        QCOMPARE(session.bridge->draftText(), QStringLiteral("new draft"));

        clickItem(session.window, retryBtn);
        QTRY_COMPARE(session.bridge->draftText(),
                     QStringLiteral("new draft\nfirst line\nsecond line"));
        QCOMPARE(composeArea->property("text").toString(),
                 QStringLiteral("new draft\nfirst line\nsecond line"));
        QVERIFY(composeArea->property("activeFocus").toBool());

        QTest::qWait(50);
        QCOMPARE(session.bridge->messages()->count(), 52);
    }

    void startupFatalErrorShowsDialog() {
        WindowSession session;
        const tapback_ffi::OpenOptions badOptions{
            .host = std::string("example.com"),
            .local = true,
            .read_only = false,
            .log_path = std::nullopt,
        };
        QVERIFY(session.open(badOptions));

        QTRY_VERIFY(!session.bridge->fatalError().isEmpty());
        QVERIFY(session.bridge->fatalError().contains(QStringLiteral("--host and --local")));

        QObject *dialog = session.window->findChild<QObject *>(QStringLiteral("fatalErrorDialog"));
        QQuickItem *dialogText = findItem(session.window, QStringLiteral("fatalErrorText"));
        QVERIFY(dialog != nullptr);
        QVERIFY(dialogText != nullptr);
        QTRY_VERIFY(dialog->property("opened").toBool());
        QVERIFY(dialog->property("visible").toBool());
        QVERIFY(
            dialogText->property("text").toString().contains(QStringLiteral("--host and --local")));

        QSignalSpy finishedSpy(session.bridge.get(), &SessionBridge::finished);
        QVERIFY(QMetaObject::invokeMethod(dialog, "reject"));
        QTRY_COMPARE(finishedSpy.count(), 1);
        QCOMPARE(finishedSpy.at(0).at(0).toInt(), 0);
    }

    void cleanQuit() {
        WindowSession session;
        QVERIFY(session.open(localOptions()));
        QTRY_VERIFY(session.bridge->linkConnected());

        QSignalSpy finishedSpy(session.bridge.get(), &SessionBridge::finished);
        session.window->close();
        QTRY_COMPARE(finishedSpy.count(), 1);
        QCOMPARE(finishedSpy.at(0).at(0).toInt(), 0);
    }

    void statusBarFitsMinimumWidth() {
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = {tapback_ffi::MessageView{
                    .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{101}},
                    .from_me = false,
                    .sender = std::string("Alex Example"),
                    .body = tapback_ffi::Body{tapback_ffi::Body::kText{""}},
                    .at = 1797076800000LL,
                    .edited = false,
                    .reply = std::nullopt,
                    .reactions = {},
                    .attachments = {tapback_ffi::AttachmentView{
                        .kind = tapback_ffi::AttachmentKind::kFile,
                        .name = "very_long_attachment_filename_that_should_elide_cleanly_"
                                "at_minimum_width.pdf",
                        .bytes = 100,
                        .preview = tapback_ffi::PreviewState{tapback_ffi::PreviewState::kNone{}},
                    }},
                    .send_state = std::nullopt,
                    .delivery = std::nullopt,
                    .thread_id = std::nullopt,
                    .thread_reply_count = 0,
                }},
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kFailed{tapback_ffi::FailReason{
                tapback_ffi::FailReason::kIncompatible{"messages.history_with_a_very_long_method_"
                                                       "name_to_force_elision_at_640px"}}}}}});
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kContactsLoading{true}});
        portPtr->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kNotice{tapback_ffi::Notice::kContactsUnavailable}});
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
            .message_id = 101,
            .index = 0,
            .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{42, 100}},
        }});

        QTRY_VERIFY(session.bridge->canReconnect() && session.bridge->contactsLoading() &&
                    !session.bridge->noticeText().isEmpty() &&
                    !session.bridge->activityText().isEmpty());

        session.window->setWidth(640);
        QQuickItem *statusBar = findItem(session.window, QStringLiteral("statusBar"));
        QQuickItem *statusRow = findItem(session.window, QStringLiteral("statusRow"));
        QQuickItem *statusLabel = findItem(session.window, QStringLiteral("statusTextLabel"));
        QQuickItem *contactsLabel =
            findItem(session.window, QStringLiteral("contactsLoadingLabel"));
        QQuickItem *reconnectButton = findItem(session.window, QStringLiteral("reconnectButton"));
        QQuickItem *noticeLabel = findItem(session.window, QStringLiteral("noticeTextLabel"));
        QQuickItem *activityLabel = findItem(session.window, QStringLiteral("activityTextLabel"));
        QVERIFY(statusBar != nullptr && statusRow != nullptr && statusLabel != nullptr &&
                contactsLabel != nullptr && reconnectButton != nullptr && noticeLabel != nullptr &&
                activityLabel != nullptr);

        QTRY_COMPARE(statusBar->width(), 640.0);
        QTRY_VERIFY(reconnectButton->isVisible() && noticeLabel->isVisible() &&
                    activityLabel->isVisible());

        const qreal rowWidth = statusRow->width();
        QVERIFY(rowWidth > 0.0 && rowWidth <= 616.0);
        for (QQuickItem *item :
             {statusLabel, contactsLabel, reconnectButton, noticeLabel, activityLabel}) {
            QTRY_VERIFY2(item->width() > 0.0 && item->x() >= 0.0 &&
                             item->x() + item->width() <= rowWidth + 0.5,
                         qPrintable(QStringLiteral("%1 out of bounds: x=%2 w=%3 rowW=%4")
                                        .arg(item->objectName())
                                        .arg(item->x())
                                        .arg(item->width())
                                        .arg(rowWidth)));
        }
        QVERIFY(reconnectButton->width() >= reconnectButton->implicitWidth() - 0.5);
        QTRY_VERIFY(statusLabel->property("truncated").toBool());
        QTRY_VERIFY(noticeLabel->property("truncated").toBool());
        QTRY_VERIFY(activityLabel->property("truncated").toBool());

        // Short status at wide width stays compact next to the indicator rather than stretching.
        session.window->setWidth(1080);
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        QTRY_COMPARE(session.bridge->statusText(), QStringLiteral("Connected"));
        QTRY_COMPARE(statusBar->width(), 1080.0);
        QTRY_VERIFY(statusLabel->width() <= statusLabel->implicitWidth() + 1.0);
        QVERIFY(!statusLabel->property("truncated").toBool());
    }

    void scrolledUpLocalSettlementKeepsViewport() {
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        std::vector<tapback_ffi::MessageView> msgs;
        const qint64 baseMs = 1797076800000LL;
        for (int i = 1; i <= 50; ++i) {
            msgs.push_back(tapback_ffi::MessageView{
                .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{i}},
                .from_me = (i % 2 == 0),
                .sender = (i % 2 == 0) ? std::nullopt : std::optional<std::string>{"Alex Example"},
                .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Message " + std::to_string(i)}},
                .at = baseMs + static_cast<int64_t>(i) * 60000,
                .edited = false,
                .reply = std::nullopt,
                .reactions = {},
                .attachments = {},
                .send_state = std::nullopt,
                .delivery = std::nullopt,
                .thread_id = std::nullopt,
                .thread_reply_count = 0,
            });
        }
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kLocal{1}},
            .from_me = true,
            .sender = std::nullopt,
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Pending local message"}},
            .at = baseMs + 51 * 60000,
            .edited = false,
            .reply = std::nullopt,
            .reactions = {},
            .attachments = {},
            .send_state = tapback_ffi::SendState::kSending,
            .delivery = std::nullopt,
            .thread_id = std::nullopt,
            .thread_reply_count = 0,
        });

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = msgs,
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});

        QTRY_COMPARE(session.bridge->messages()->count(), 51);
        QQuickItem *listView = findItem(session.window, QStringLiteral("messageListView"));
        QVERIFY(listView != nullptr);
        QTRY_VERIFY(listView->property("contentHeight").toReal() >
                    listView->property("height").toReal());
        QTRY_VERIFY(session.bridge->atBottom());
        QTRY_VERIFY(listView->property("atYEnd").toBool());
        QTest::qWait(50);

        const QPointF viewCenter =
            listView->mapToScene(QPointF(listView->width() / 2.0, listView->height() / 2.0));
        QWheelEvent wheelUp(viewCenter, session.window->mapToGlobal(viewCenter), QPoint(0, 0),
                            QPoint(0, 240), Qt::NoButton, Qt::NoModifier, Qt::NoScrollPhase, false);
        QCoreApplication::sendEvent(session.window, &wheelUp);
        QTRY_VERIFY(!session.bridge->atBottom());
        QTRY_VERIFY(!listView->property("moving").toBool());
        QTest::qWait(100);
        QVERIFY(!listView->property("atYEnd").toBool());

        const qreal anchoredY = listView->property("contentY").toReal();
        const int anchoredTopIdx = topVisibleIndex(listView);
        QVERIFY(anchoredTopIdx >= 0);

        QSignalSpy modelResetSpy(session.bridge->messages(), &QAbstractItemModel::modelReset);
        msgs.back() = tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{900}},
            .from_me = true,
            .sender = std::nullopt,
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Pending local message"}},
            .at = baseMs + 51 * 60000,
            .edited = false,
            .reply = std::nullopt,
            .reactions = {},
            .attachments = {},
            .send_state = std::nullopt,
            .delivery =
                tapback_ffi::DeliveryStatus{tapback_ffi::DeliveryStatus::kDelivered{std::nullopt}},
            .thread_id = std::nullopt,
            .thread_reply_count = 0,
        };
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{901}},
            .from_me = false,
            .sender = std::string("Alex Example"),
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Concurrent reply"}},
            .at = baseMs + 52 * 60000,
            .edited = false,
            .reply = std::nullopt,
            .reactions = {},
            .attachments = {},
            .send_state = std::nullopt,
            .delivery = std::nullopt,
            .thread_id = std::nullopt,
            .thread_reply_count = 0,
        });
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = msgs,
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});

        QTRY_COMPARE(session.bridge->messages()->count(), 52);
        QTRY_COMPARE(session.bridge->messages()
                         ->index(50, 0)
                         .data(MessagesModel::MessageIdRole)
                         .toLongLong(),
                     qint64(900));
        QTest::qWait(50);

        QCOMPARE(modelResetSpy.count(), 0);
        QVERIFY(!session.bridge->atBottom());
        QVERIFY(!listView->property("atYEnd").toBool());
        QVERIFY2(qAbs(listView->property("contentY").toReal() - anchoredY) < 1.0,
                 qPrintable(QStringLiteral("expected contentY ~%1, got %2")
                                .arg(anchoredY)
                                .arg(listView->property("contentY").toReal())));
        QCOMPARE(topVisibleIndex(listView), anchoredTopIdx);
    }

    void unifiedInlineSidebarSearchNavigationAndJump() {
        QTemporaryDir scriptDir;
        QVERIFY(scriptDir.isValid());
        const QString baseScript = qEnvironmentVariable("TAPBACK_FAKE_IMSG_SCRIPT");
        const QString searchScript = scriptDir.filePath(QStringLiteral("search_jump.json"));
        QVERIFY(writeSearchJumpScript(baseScript, searchScript));
        ScopedFakeImsgEnv env(searchScript);

        WindowSession session;
        QVERIFY(session.open(localOptions()));
        // Open chat 1 first so its 50 live-tail messages claim once.messages.history before
        // sidebar search changes prefetch targets.
        QVERIFY(openFirstChatAndWait(session, 50, 3));

        QVERIFY(session.window->findChild<QObject *>(QStringLiteral("searchDialog")) == nullptr);
        QVERIFY(findItem(session.window, QStringLiteral("searchChatsButton")) == nullptr);
        QVERIFY(findItem(session.window, QStringLiteral("findInChatButton")) == nullptr);
        QVERIFY(findItem(session.window, QStringLiteral("chatFilterField")) == nullptr);
        QVERIFY(findItem(session.window, QStringLiteral("clearChatFilterButton")) == nullptr);

        QQuickItem *chatListView = findItem(session.window, QStringLiteral("chatListView"));
        QQuickItem *chatSearchField = findItem(session.window, QStringLiteral("chatSearchField"));
        QQuickItem *searchResultsView =
            findItem(session.window, QStringLiteral("searchResultsView"));
        QObject *newChatDialog =
            session.window->findChild<QObject *>(QStringLiteral("newChatDialog"));
        QVERIFY(chatListView != nullptr && chatSearchField != nullptr &&
                searchResultsView != nullptr && newChatDialog != nullptr);
        QCOMPARE(chatListView->property("count").toInt(), 3);
        QVERIFY(chatListView->isVisible());
        QVERIFY(!searchResultsView->isVisible());

        // 1. Ctrl+F focuses chatSearchField; typing switches chatListView -> searchResultsView,
        //    and clicking a chat hit opens that chat and clears inline search.
        QTest::keyClick(session.window, Qt::Key_F, Qt::ControlModifier);
        QTRY_VERIFY(chatSearchField->property("activeFocus").toBool());
        typeText(session.window, QStringLiteral("Weekend"));
        QTRY_VERIFY(!chatListView->isVisible());
        QTRY_VERIFY(searchResultsView->isVisible());
        QTRY_COMPARE(session.bridge->search()->chatMatchCount(), 1);
        QCOMPARE(searchResultsView->property("count").toInt(), 1);

        QQuickItem *chatHitRow = nullptr;
        QTRY_VERIFY((chatHitRow = findItem(session.window, QStringLiteral("searchResultRow_0"))) !=
                    nullptr);
        clickItem(session.window, chatHitRow);
        QTRY_COMPARE(session.bridge->activeChatId(), qint64(2));
        QTRY_COMPARE(chatSearchField->property("text").toString(), QString());
        QTRY_VERIFY(chatListView->isVisible());
        QTRY_VERIFY(!searchResultsView->isVisible());

        // 2. Ctrl+K also focuses chatSearchField; Ctrl+N / Ctrl+P step search rows without
        //    opening newChatDialog, and clicking a message hit jumps while keeping
        //    searchResultsView visible.
        QTest::keyClick(session.window, Qt::Key_K, Qt::ControlModifier);
        QTRY_VERIFY(chatSearchField->property("activeFocus").toBool());
        typeText(session.window, QStringLiteral("archived"));
        QTRY_VERIFY(!chatListView->isVisible());
        QTRY_VERIFY(searchResultsView->isVisible());
        QTRY_COMPARE(session.bridge->search()->messageHitCount(), 2);
        QCOMPARE(searchResultsView->property("count").toInt(), 2);
        QCOMPARE(searchResultsView->property("currentIndex").toInt(), 0);

        QTest::keyClick(session.window, Qt::Key_N, Qt::ControlModifier);
        QTRY_COMPARE(searchResultsView->property("currentIndex").toInt(), 1);
        QVERIFY(!newChatDialog->property("opened").toBool());

        QTest::keyClick(session.window, Qt::Key_P, Qt::ControlModifier);
        QTRY_COMPARE(searchResultsView->property("currentIndex").toInt(), 0);
        QVERIFY(!newChatDialog->property("opened").toBool());

        QQuickItem *hitRow0 = nullptr;
        QTRY_VERIFY((hitRow0 = findItem(session.window, QStringLiteral("searchResultRow_0"))) !=
                    nullptr);
        clickItem(session.window, hitRow0);

        QTRY_VERIFY(session.bridge->hasActiveChat());
        QTRY_COMPARE(session.bridge->activeChatId(), qint64(1));
        QTRY_VERIFY(session.bridge->hasNewer());
        QTRY_VERIFY(!session.bridge->loadingNewer());
        QTRY_COMPARE(session.bridge->messages()->count(), 21);
        QCOMPARE(session.bridge->activeSearchQuery(), QStringLiteral("archived"));
        QCOMPARE(session.bridge->searchMatchCount(), 21);
        QCOMPARE(session.bridge->currentSearchMatchIndex(), 9);
        QVERIFY(searchResultsView->isVisible());
        QCOMPARE(chatSearchField->property("text").toString(), QStringLiteral("archived"));

        QQuickItem *searchMatchBar = findItem(session.window, QStringLiteral("searchMatchBar"));
        QQuickItem *searchMatchLabel = findItem(session.window, QStringLiteral("searchMatchLabel"));
        QQuickItem *jumpBanner = findItem(session.window, QStringLiteral("jumpToLatestBanner"));
        QQuickItem *listView = findItem(session.window, QStringLiteral("messageListView"));
        QVERIFY(searchMatchBar != nullptr && searchMatchLabel != nullptr && jumpBanner != nullptr &&
                listView != nullptr);
        QTRY_VERIFY(searchMatchBar->isVisible() && searchMatchBar->height() > 0.0);
        QTRY_VERIFY(jumpBanner->isVisible() && jumpBanner->height() > 0.0);
        QCOMPARE(searchMatchLabel->property("text").toString(),
                 QStringLiteral("Search: \"archived\" · 10/21"));

        QTRY_VERIFY(!session.bridge->atBottom());
        QTRY_VERIFY(!listView->property("atYEnd").toBool());
        QQuickItem *hitBubble = nullptr;
        QTRY_VERIFY((hitBubble = findItem(session.window,
                                          QStringLiteral("messageBubble_row_10"))) != nullptr);
        QTRY_VERIFY([&] {
            const qreal contentY = listView->property("contentY").toReal();
            const qreal viewH = listView->height();
            return hitBubble->y() + hitBubble->height() > contentY &&
                   hitBubble->y() < contentY + viewH;
        }());
        QTest::qWait(50);
        QVERIFY(!session.bridge->atBottom());
        QVERIFY(!listView->property("atYEnd").toBool());

        QQuickItem *nextMatchBtn = findItem(session.window, QStringLiteral("nextMatchButton"));
        QQuickItem *prevMatchBtn = findItem(session.window, QStringLiteral("prevMatchButton"));
        QVERIFY(nextMatchBtn != nullptr && prevMatchBtn != nullptr);
        clickItem(session.window, nextMatchBtn);
        QTRY_COMPARE(session.bridge->currentSearchMatchIndex(), 10);
        QCOMPARE(searchMatchLabel->property("text").toString(),
                 QStringLiteral("Search: \"archived\" · 11/21"));

        clickItem(session.window, prevMatchBtn);
        QTRY_COMPARE(session.bridge->currentSearchMatchIndex(), 9);
        QCOMPARE(searchMatchLabel->property("text").toString(),
                 QStringLiteral("Search: \"archived\" · 10/21"));
        hitBubble = findItem(session.window, QStringLiteral("messageBubble_row_10"));
        QVERIFY(hitBubble != nullptr);
        QTRY_VERIFY(hitBubble->property("isCurrentSearchMatch").toBool());
        QVERIFY(searchResultsView->isVisible());

        // 3. First Esc clears inline search while keeping focus and match highlights; a second
        //    Esc from the empty focused search field clears match highlights. Moving focus outside
        //    search lets Ctrl+N open New Chat.
        clickItem(session.window, chatSearchField);
        QTRY_VERIFY(chatSearchField->property("activeFocus").toBool());
        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_COMPARE(chatSearchField->property("text").toString(), QString());
        QTRY_VERIFY(chatListView->isVisible());
        QTRY_VERIFY(!searchResultsView->isVisible());
        QVERIFY(searchMatchBar->isVisible());
        QCOMPARE(session.bridge->activeSearchQuery(), QStringLiteral("archived"));
        QTRY_VERIFY(chatSearchField->property("activeFocus").toBool());

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_VERIFY(session.bridge->activeSearchQuery().isEmpty());
        QCOMPARE(session.bridge->searchMatchCount(), 0);
        QTRY_VERIFY(!hitBubble->property("isCurrentSearchMatch").toBool());
        QTRY_VERIFY(!searchMatchBar->isVisible());
        QVERIFY(jumpBanner->isVisible());

        QQuickItem *composeArea = findItem(session.window, QStringLiteral("composeTextArea"));
        QVERIFY(composeArea != nullptr);
        clickItem(session.window, composeArea);
        QTRY_VERIFY(composeArea->property("activeFocus").toBool());
        QVERIFY(!chatSearchField->property("activeFocus").toBool());

        QTest::keyClick(session.window, Qt::Key_N, Qt::ControlModifier);
        QTRY_VERIFY(newChatDialog->property("opened").toBool());
        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_VERIFY(!newChatDialog->property("opened").toBool());

        QQuickItem *jumpLatestBtn = findItem(session.window, QStringLiteral("jumpToLatestButton"));
        QVERIFY(jumpLatestBtn != nullptr);
        clickItem(session.window, jumpLatestBtn);
        QTRY_VERIFY(!session.bridge->hasNewer());
        QTRY_COMPARE(session.bridge->messages()->count(), 50);
        QTRY_VERIFY(session.bridge->atBottom());
        QTRY_VERIFY(listView->property("atYEnd").toBool());
        QTRY_VERIFY(!jumpBanner->isVisible());
    }

    void newChatDialogVirtualDirectChatAndTransition() {
        QTemporaryDir scriptDir;
        QVERIFY(scriptDir.isValid());
        const QString baseScript = qEnvironmentVariable("TAPBACK_FAKE_IMSG_SCRIPT");
        const QString directScript = scriptDir.filePath(QStringLiteral("direct_chat.json"));
        QVERIFY(writeDirectChatScript(baseScript, directScript));
        ScopedFakeImsgEnv env(directScript);

        {
            WindowSession session;
            QVERIFY(session.open(localOptions()));
            QTRY_VERIFY(session.bridge->linkConnected());
            QTRY_COMPARE(session.bridge->chats()->count(), 3);

            QTest::keyClick(session.window, Qt::Key_T, Qt::ControlModifier);
            QObject *newChatDialog =
                session.window->findChild<QObject *>(QStringLiteral("newChatDialog"));
            QVERIFY(newChatDialog != nullptr);
            QTRY_VERIFY(newChatDialog->property("opened").toBool());

            QQuickItem *newChatInput = findItem(session.window, QStringLiteral("newChatInput"));
            QQuickItem *errorLabel = findItem(session.window, QStringLiteral("newChatErrorLabel"));
            QVERIFY(newChatInput != nullptr && errorLabel != nullptr);
            QTRY_VERIFY(newChatInput->property("activeFocus").toBool());

            typeText(session.window, QStringLiteral("invalid-contact"));
            QTest::keyClick(session.window, Qt::Key_Return);
            QTRY_VERIFY(errorLabel->isVisible());
            QCOMPARE(errorLabel->property("text").toString(),
                     QStringLiteral("Enter a phone number or email address"));

            QQuickItem *clearBtn = findItem(session.window, QStringLiteral("clearNewChatButton"));
            QVERIFY(clearBtn != nullptr);
            clickItem(session.window, clearBtn);
            QTRY_VERIFY(!errorLabel->isVisible());

            typeText(session.window, QStringLiteral("+15555550199"));
            QTRY_COMPARE(session.bridge->newChat()->count(), 1);
            QCOMPARE(
                session.bridge->newChat()->index(0, 0).data(NewChatModel::TitleRole).toString(),
                QStringLiteral("Start new chat with +15555550199"));

            QQuickItem *directRow = nullptr;
            QTRY_VERIFY((directRow = findItem(session.window, QStringLiteral("newChatRow_0"))) !=
                        nullptr);
            clickItem(session.window, directRow);
            QTRY_VERIFY(!newChatDialog->property("opened").toBool());

            QTRY_VERIFY(session.bridge->isDirect());
            QVERIFY(!session.bridge->hasActiveChat());
            QCOMPARE(session.bridge->directTo(), QStringLiteral("+15555550199"));

            QQuickItem *directBadge = findItem(session.window, QStringLiteral("directChatBadge"));
            QQuickItem *directEmpty =
                findItem(session.window, QStringLiteral("directEmptyPlaceholder"));
            QQuickItem *emptyPlaceholder =
                findItem(session.window, QStringLiteral("emptyChatPlaceholder"));
            QQuickItem *closeDirectBtn =
                findItem(session.window, QStringLiteral("closeDirectButton"));
            QVERIFY(directBadge != nullptr && directEmpty != nullptr &&
                    emptyPlaceholder != nullptr && closeDirectBtn != nullptr);
            QTRY_VERIFY(directBadge->isVisible());
            QTRY_VERIFY(directEmpty->isVisible());

            clickItem(session.window, closeDirectBtn);
            QTRY_VERIFY(!session.bridge->isDirect());
            QVERIFY(!session.bridge->hasActiveChat());
            QTRY_VERIFY(!directBadge->isVisible());
            QTRY_VERIFY(!directEmpty->isVisible());
            QTRY_VERIFY(emptyPlaceholder->isVisible());

            QTest::keyClick(session.window, Qt::Key_T, Qt::ControlModifier);
            QTRY_VERIFY(newChatDialog->property("opened").toBool());
            QTRY_VERIFY(newChatInput->property("activeFocus").toBool());
            typeText(session.window, QStringLiteral("+15555550199"));
            QTRY_COMPARE(session.bridge->newChat()->count(), 1);
            QTest::keyClick(session.window, Qt::Key_Return);
            QTRY_VERIFY(!newChatDialog->property("opened").toBool());
            QTRY_VERIFY(session.bridge->isDirect());
            QTRY_VERIFY(directBadge->isVisible());
            QTRY_VERIFY(directEmpty->isVisible());

            QQuickItem *composeArea = findItem(session.window, QStringLiteral("composeTextArea"));
            QVERIFY(composeArea != nullptr);
            QTRY_VERIFY(composeArea->property("activeFocus").toBool());
            typeText(session.window, QStringLiteral("Hello new contact"));
            QTest::keyClick(session.window, Qt::Key_Return);

            QTRY_VERIFY(session.bridge->hasActiveChat());
            QVERIFY(!session.bridge->isDirect());
            QCOMPARE(session.bridge->activeChatId(), qint64(42));
            QTRY_VERIFY(!directBadge->isVisible());
            QTRY_VERIFY(!directEmpty->isVisible());
            QTRY_VERIFY(findItem(session.window, QStringLiteral("chatRow_42")) != nullptr);
            QTRY_COMPARE(session.bridge->messages()->count(), 1);
            QQuickItem *sentBubble = nullptr;
            QTRY_VERIFY((sentBubble = findItem(
                             session.window, QStringLiteral("messageBubble_row_950"))) != nullptr);
            QQuickItem *body950 = findItem(sentBubble, QStringLiteral("bodyTextEdit"));
            QVERIFY(body950 != nullptr);
            QCOMPARE(body950->property("text").toString(), QStringLiteral("Hello new contact"));
        }

        // Verify ComposeBar preserves an in-progress follow-up draft across the Direct(None) ->
        // Conversation transition deterministically.
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession stubSession;
        QVERIFY(stubSession.openPort(std::move(port)));

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        portPtr->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "+15555550199",
                .messages = {},
                .can_send = true,
            }}});
        QTRY_VERIFY(stubSession.bridge->isDirect());

        QQuickItem *composeArea = findItem(stubSession.window, QStringLiteral("composeTextArea"));
        QVERIFY(composeArea != nullptr);
        clickItem(stubSession.window, composeArea);
        QTRY_VERIFY(composeArea->property("activeFocus").toBool());
        typeText(stubSession.window, QStringLiteral("follow-up draft"));
        QCOMPARE(stubSession.bridge->draftText(), QStringLiteral("follow-up draft"));

        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kDirectConversation{std::nullopt}});
        QTRY_VERIFY(!stubSession.bridge->isDirect());
        QTRY_VERIFY(!composeArea->property("activeFocus").toBool());
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 42,
                .title = "+15555550199",
                .is_group = false,
                .messages = {},
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});
        QTRY_VERIFY(stubSession.bridge->hasActiveChat());
        QVERIFY(!stubSession.bridge->isDirect());
        QCOMPARE(stubSession.bridge->activeChatId(), qint64(42));
        QTRY_COMPARE(stubSession.bridge->draftText(), QStringLiteral("follow-up draft"));
        QTRY_COMPARE(composeArea->property("text").toString(), QStringLiteral("follow-up draft"));
        QTRY_VERIFY(composeArea->property("activeFocus").toBool());
    }

    void attachmentsChipClipboardPasteDropAndRetry() {
        QTemporaryDir scriptDir;
        QVERIFY(scriptDir.isValid());
        const QString baseScript = qEnvironmentVariable("TAPBACK_FAKE_IMSG_SCRIPT");
        const QString retryScript = scriptDir.filePath(QStringLiteral("attachment_retry.json"));
        QVERIFY(writeAttachmentRetryScript(baseScript, retryScript));
        ScopedFakeImsgEnv env(retryScript);

        const QString cacheHome = qEnvironmentVariable("XDG_CACHE_HOME");
        QVERIFY(!cacheHome.isEmpty());

        QImage sampleImg(16, 16, QImage::Format_ARGB32);
        sampleImg.fill(Qt::blue);
        const QString samplePngPath = scriptDir.filePath(QStringLiteral("sample.png"));
        QVERIFY(sampleImg.save(samplePngPath, "PNG"));

        QClipboard *clipboard = QGuiApplication::clipboard();
        QVERIFY(clipboard != nullptr);
        clipboard->clear();
        const auto clearClipboard = qScopeGuard([clipboard] { clipboard->clear(); });

        WindowSession session;
        QVERIFY(session.open(localOptions()));
        QVERIFY(openFirstChatAndWait(session, 50));
        QTRY_VERIFY(session.bridge->canSend());

        QQuickItem *stagedChip = findItem(session.window, QStringLiteral("stagedAttachmentChip"));
        QQuickItem *stagedLabel = findItem(session.window, QStringLiteral("stagedAttachmentLabel"));
        QQuickItem *clearAttBtn =
            findItem(session.window, QStringLiteral("clearStagedAttachmentButton"));
        QQuickItem *composeArea = findItem(session.window, QStringLiteral("composeTextArea"));
        QVERIFY(stagedChip != nullptr && stagedLabel != nullptr && clearAttBtn != nullptr &&
                composeArea != nullptr);

        QVERIFY(session.bridge->stageAttachmentUrl(QUrl::fromLocalFile(samplePngPath)));
        QTRY_VERIFY(stagedChip->isVisible() && stagedChip->height() > 0.0);
        QTRY_VERIFY(clearAttBtn->isVisible() && clearAttBtn->x() > 0.0 &&
                    clearAttBtn->mapToScene(QPointF(0.0, clearAttBtn->height())).y() <
                        composeArea->mapToScene(QPointF(0.0, 0.0)).y());
        const QString expectedSize =
            tapback::fmt::formatFileSize(static_cast<uint64_t>(QFileInfo(samplePngPath).size()));
        QCOMPARE(stagedLabel->property("text").toString(),
                 QStringLiteral("sample.png · %1").arg(expectedSize));

        clickItem(session.window, clearAttBtn);
        QTRY_VERIFY(!session.bridge->hasStagedAttachment());
        QTRY_VERIFY(!stagedChip->isVisible());

        clipboard->setImage(sampleImg);
        clickItem(session.window, composeArea);
        QTRY_VERIFY(composeArea->property("activeFocus").toBool());
        QTest::keyClick(session.window, Qt::Key_V, Qt::ControlModifier);

        QTRY_VERIFY(session.bridge->hasStagedAttachment());
        QTRY_VERIFY(stagedChip->isVisible());
        const QString clipboardName = session.bridge->stagedAttachmentName();
        QVERIFY(clipboardName.startsWith(QStringLiteral("clipboard-")));
        QVERIFY(clipboardName.endsWith(QStringLiteral(".png")));
        QVERIFY(stagedLabel->property("text").toString().contains(clipboardName));
        QVERIFY(QFileInfo(session.bridge->stagedAttachmentPath())
                    .canonicalFilePath()
                    .startsWith(QFileInfo(cacheHome).canonicalFilePath()));

        clipboard->clear();
        clipboard->setText(QStringLiteral("pasted caption"));
        QTest::keyClick(session.window, Qt::Key_V, Qt::ControlModifier);
        QTRY_COMPARE(session.bridge->draftText(), QStringLiteral("pasted caption"));
        QCOMPARE(composeArea->property("text").toString(), QStringLiteral("pasted caption"));
        QCOMPARE(session.bridge->stagedAttachmentName(), clipboardName);

        QVERIFY(!session.bridge->stageDroppedUrls(
            {QUrl(QStringLiteral("https://example.com/file.png"))}));
        QCOMPARE(session.bridge->activityText(),
                 QStringLiteral("Only local files can be attached"));
        QCOMPARE(session.bridge->stagedAttachmentName(), clipboardName);

        QVERIFY(session.bridge->stageDroppedUrls({QUrl::fromLocalFile(samplePngPath)}));
        QTRY_COMPARE(session.bridge->stagedAttachmentName(), QStringLiteral("sample.png"));
        QCOMPARE(stagedLabel->property("text").toString(),
                 QStringLiteral("sample.png · %1").arg(expectedSize));

        QTest::keyClick(session.window, Qt::Key_Return);
        QTRY_COMPARE(session.bridge->messages()->count(), 51);
        QTRY_VERIFY(!session.bridge->hasStagedAttachment());
        QTRY_VERIFY(!stagedChip->isVisible());
        QVERIFY(composeArea->property("text").toString().isEmpty());

        const QModelIndex failedIdx = session.bridge->messages()->index(50, 0);
        QTRY_VERIFY(failedIdx.data(MessagesModel::MessageKeyKindRole).toBool() &&
                    failedIdx.data(MessagesModel::CanRetryRole).toBool() &&
                    failedIdx.data(MessagesModel::SendFailedRole).toBool());
        const qint64 localId = failedIdx.data(MessagesModel::MessageIdRole).toLongLong();

        QQuickItem *failedBubble = nullptr;
        QQuickItem *retryBtn = nullptr;
        QTRY_VERIFY((failedBubble = findItem(
                         session.window, QStringLiteral("messageBubble_local_%1").arg(localId))) !=
                        nullptr &&
                    (retryBtn = findItem(failedBubble, QStringLiteral("retryButton"))) != nullptr);
        QQuickItem *listView = findItem(session.window, QStringLiteral("messageListView"));
        QVERIFY(listView != nullptr);
        QTRY_VERIFY(retryBtn->isVisible());
        QTRY_VERIFY(session.bridge->atBottom());
        QTRY_VERIFY(retryBtn->mapToScene(QPointF(0.0, 0.0)).y() >=
                        listView->mapToScene(QPointF(0.0, 0.0)).y() &&
                    retryBtn->mapToScene(QPointF(0.0, retryBtn->height())).y() <=
                        listView->mapToScene(QPointF(0.0, listView->height())).y() + 0.5);
        clickItem(session.window, retryBtn);

        QTRY_VERIFY(session.bridge->hasStagedAttachment());
        QCOMPARE(session.bridge->stagedAttachmentName(), QStringLiteral("sample.png"));
        QTRY_VERIFY(stagedChip->isVisible());
        QCOMPARE(stagedLabel->property("text").toString(),
                 QStringLiteral("sample.png · %1").arg(expectedSize));
        QCOMPARE(session.bridge->draftText(), QStringLiteral("pasted caption"));
        QCOMPARE(composeArea->property("text").toString(), QStringLiteral("pasted caption"));
    }

    void overflowMenuImessageBlueZoomAndShortcutsDialog() {
        WindowSession session;
        QVERIFY(session.open(localOptions()));
        QVERIFY(openFirstChatAndWait(session, 50));

        QVERIFY(findItem(session.window, QStringLiteral("mainMenuBar")) == nullptr);
        QVERIFY(session.window->findChild<QObject *>(QStringLiteral("mainMenuBar")) == nullptr);

        QQuickItem *chatListPane = findItem(session.window, QStringLiteral("chatListPane"));
        QQuickItem *menuButton = findItem(session.window, QStringLiteral("menuButton"));
        QObject *overflowMenu =
            session.window->findChild<QObject *>(QStringLiteral("overflowMenu"));
        QObject *blueAction =
            session.window->findChild<QObject *>(QStringLiteral("imessageBlueAction"));
        QVERIFY(chatListPane != nullptr && menuButton != nullptr && overflowMenu != nullptr &&
                blueAction != nullptr);

        const qreal baseMenuWidth = overflowMenu->property("width").toReal();
        QVERIFY2(
            baseMenuWidth >= 260.0,
            qPrintable(
                QStringLiteral("expected overflowMenu.width >= 260, got %1").arg(baseMenuWidth)));
        QVERIFY(!chatListPane->property("menuOpen").toBool());

        const char *expectedItems[] = {
            "newChatMenuItem",      "attachFileMenuItem",   "knownContactsMenuItem",
            "imessageBlueMenuItem", "zoomInMenuItem",       "zoomOutMenuItem",
            "resetZoomMenuItem",    "jumpToLatestMenuItem", "closeDirectMenuItem",
            "reconnectMenuItem",    "shortcutsMenuItem",    "quitMenuItem",
        };
        for (const char *itemName : expectedItems) {
            QVERIFY(session.window->findChild<QObject *>(QString::fromLatin1(itemName)) != nullptr);
        }

        QQuickItem *bubble102 = nullptr;
        QQuickItem *bubbleRect102 = nullptr;
        QTRY_VERIFY((bubble102 = findItem(session.window,
                                          QStringLiteral("messageBubble_row_102"))) != nullptr &&
                    (bubbleRect102 = findItem(bubble102, QStringLiteral("bubbleRect"))) != nullptr);

        QVERIFY(!session.settings->useImessageBlue());
        QVERIFY(!blueAction->property("checked").toBool());

        // Open overflowMenu via menuButton and toggle Use iMessage Blue.
        clickItem(session.window, menuButton);
        QTRY_VERIFY(overflowMenu->property("opened").toBool());
        QVERIFY(chatListPane->property("menuOpen").toBool());
        QVERIFY(overflowMenu->property("width").toReal() >= 260.0);
        QQuickItem *blueMenuItem = findItem(session.window, QStringLiteral("imessageBlueMenuItem"));
        QVERIFY(blueMenuItem != nullptr);
        clickItem(session.window, blueMenuItem);

        QTRY_VERIFY(!overflowMenu->property("opened").toBool());
        QTRY_VERIFY(!chatListPane->property("menuOpen").toBool());
        QTRY_VERIFY(session.settings->useImessageBlue());
        QVERIFY(blueAction->property("checked").toBool());

        const QPalette originalPalette = QGuiApplication::palette();
        const auto restorePalette =
            qScopeGuard([originalPalette] { QGuiApplication::setPalette(originalPalette); });
        const bool isDark = session.window->property("darkTheme").toBool();
        const QColor expectedBlue(isDark ? QStringLiteral("#0A84FF") : QStringLiteral("#007AFF"));
        QTRY_COMPARE(session.window->property("accentColor").value<QColor>(), expectedBlue);
        QTRY_COMPARE(bubbleRect102->property("color").value<QColor>(), expectedBlue);

        QPalette flippedPalette = originalPalette;
        flippedPalette.setColor(QPalette::Window,
                                isDark ? QColor(0xf5, 0xf5, 0xf5) : QColor(0x1e, 0x1e, 0x1e));
        QGuiApplication::setPalette(flippedPalette);
        const QColor expectedAltBlue(isDark ? QStringLiteral("#007AFF")
                                            : QStringLiteral("#0A84FF"));
        QTRY_COMPARE(session.window->property("darkTheme").toBool(), !isDark);
        QTRY_COMPARE(session.window->property("accentColor").value<QColor>(), expectedAltBlue);
        QTRY_COMPARE(bubbleRect102->property("color").value<QColor>(), expectedAltBlue);
        QGuiApplication::setPalette(originalPalette);
        QTRY_COMPARE(session.window->property("darkTheme").toBool(), isDark);

        session.settings->keep();
        QFile confFile(session.settingsDir.filePath(QStringLiteral("tapback-qt.conf")));
        QVERIFY(confFile.open(QIODevice::ReadOnly));
        QVERIFY(
            QString::fromUtf8(confFile.readAll()).contains(QStringLiteral("useImessageBlue=true")));

        clickItem(session.window, menuButton);
        QTRY_VERIFY(overflowMenu->property("opened").toBool());
        clickItem(session.window, blueMenuItem);
        QTRY_VERIFY(!overflowMenu->property("opened").toBool());
        QTRY_VERIFY(!session.settings->useImessageBlue());
        QVERIFY(!blueAction->property("checked").toBool());
        QTRY_VERIFY(bubbleRect102->property("color").value<QColor>() != expectedBlue);
        QTRY_COMPARE(bubbleRect102->property("color").value<QColor>(),
                     session.window->property("accentColor").value<QColor>());

        const qreal initialSize = session.settings->windowTextSize();
        QVERIFY(initialSize >= 8.0 && initialSize <= 24.0);

        QTest::keyClick(session.window, Qt::Key_Equal, Qt::ControlModifier);
        QTRY_COMPARE(session.settings->windowTextSize(), initialSize + 1.0);
        QCOMPARE(session.window->property("font").value<QFont>().pointSizeF(), initialSize + 1.0);

        QTest::keyClick(session.window, Qt::Key_Equal, Qt::ControlModifier);
        QTRY_COMPARE(session.settings->windowTextSize(), initialSize + 2.0);

        QTest::keyClick(session.window, Qt::Key_Minus, Qt::ControlModifier);
        QTRY_COMPARE(session.settings->windowTextSize(), initialSize + 1.0);

        QTest::keyClick(session.window, Qt::Key_0, Qt::ControlModifier);
        QTRY_COMPARE(session.settings->windowTextSize(), initialSize);

        QQuickItem *chatSearchField = findItem(session.window, QStringLiteral("chatSearchField"));
        QQuickItem *clearSearchBtn =
            findItem(session.window, QStringLiteral("clearChatSearchButton"));
        QVERIFY(chatSearchField != nullptr && clearSearchBtn != nullptr);
        clickItem(session.window, chatSearchField);
        typeText(session.window, QStringLiteral("a"));
        QTRY_VERIFY(clearSearchBtn->isVisible());
        const qreal baseClearHeight = clearSearchBtn->height();
        QVERIFY(baseClearHeight >= 18.0);

        session.settings->setWindowTextSize(24);
        QTRY_COMPARE(session.window->property("font").value<QFont>().pointSizeF(), 24.0);
        QTRY_VERIFY(overflowMenu->property("width").toReal() > baseMenuWidth);
        QTRY_VERIFY(clearSearchBtn->height() > baseClearHeight);
        QCOMPARE(clearSearchBtn->width(), clearSearchBtn->height());
        QTRY_VERIFY(clearSearchBtn->height() <= chatSearchField->height() + 0.5);

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_COMPARE(chatSearchField->property("text").toString(), QString());

        QTest::keyClick(session.window, Qt::Key_0, Qt::ControlModifier);
        QTRY_COMPARE(session.settings->windowTextSize(), initialSize);
        QTRY_COMPARE(overflowMenu->property("width").toReal(), baseMenuWidth);

        QTest::keyClick(session.window, Qt::Key_F1);
        QObject *shortcutsDialog =
            session.window->findChild<QObject *>(QStringLiteral("shortcutsDialog"));
        QVERIFY(shortcutsDialog != nullptr);
        QTRY_VERIFY(shortcutsDialog->property("opened").toBool());
        QVERIFY(shortcutsDialog->property("visible").toBool());

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_VERIFY(!shortcutsDialog->property("opened").toBool());
        QVERIFY(!shortcutsDialog->property("visible").toBool());
    }

    void historicalPrependAndIncrementalLiveTailScroll() {
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        constexpr qint64 baseMs = 1797076800000LL;
        auto makeMsg = [](int id, bool fromMe, const std::string &text) {
            return tapback_ffi::MessageView{
                .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{id}},
                .from_me = fromMe,
                .sender = fromMe ? std::nullopt : std::optional<std::string>{"Alex Example"},
                .body = tapback_ffi::Body{tapback_ffi::Body::kText{text}},
                .at = baseMs + static_cast<int64_t>(id) * 60000,
                .edited = false,
                .reply = std::nullopt,
                .reactions = {},
                .attachments = {},
                .send_state = std::nullopt,
                .delivery = std::nullopt,
                .thread_id = std::nullopt,
                .thread_reply_count = 0,
            };
        };

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});

        // Short historical window (atYEnd == true, has_newer == true).
        std::vector<tapback_ffi::MessageView> page1{
            makeMsg(10, false, "Older anchor 10"),
            makeMsg(11, true, "Older anchor 11"),
        };
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = page1,
                .has_older = true,
                .loading_older = false,
                .has_newer = true,
                .loading_newer = false,
                .can_send = true,
            }}});
        QTRY_COMPARE(session.bridge->messages()->count(), 2);
        QVERIFY(session.bridge->hasNewer());

        QQuickItem *pane = findItem(session.window, QStringLiteral("conversationPane"));
        QQuickItem *listView = findItem(session.window, QStringLiteral("messageListView"));
        QVERIFY(pane != nullptr && listView != nullptr);

        // Prepending older messages while atYEnd && hasNewer must keep stickToBottom == false.
        std::vector<tapback_ffi::MessageView> prepended{
            makeMsg(9, false, "Older anchor 9"),
            makeMsg(10, false, "Older anchor 10"),
            makeMsg(11, true, "Older anchor 11"),
        };
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = prepended,
                .has_older = false,
                .loading_older = false,
                .has_newer = true,
                .loading_newer = false,
                .can_send = true,
            }}});
        QTRY_COMPARE(session.bridge->messages()->count(), 3);
        QTRY_VERIFY(!pane->property("stickToBottom").toBool());

        // Incremental (prefixLen > 0) update transitioning hasNewer true -> false scrolls to
        // bottom.
        std::vector<tapback_ffi::MessageView> liveTail = prepended;
        for (int id = 12; id <= 60; ++id) {
            liveTail.push_back(makeMsg(id, (id % 2) == 0, "Message " + std::to_string(id)));
        }
        QSignalSpy modelResetSpy(session.bridge->messages(), &QAbstractItemModel::modelReset);
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = liveTail,
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});
        QTRY_COMPARE(session.bridge->messages()->count(), 52);
        QVERIFY(!session.bridge->hasNewer());
        QCOMPARE(modelResetSpy.count(), 0);
        QTRY_VERIFY(pane->property("stickToBottom").toBool());
        QTRY_VERIFY(listView->property("contentHeight").toReal() >
                    listView->property("height").toReal());
        QTRY_VERIFY(listView->property("atYEnd").toBool());
        QTRY_VERIFY(session.bridge->atBottom());
        QTest::qWait(50);

        // Scroll up so stickToBottom clears, then sendCurrentDraft() restores stickToBottom and
        // scrolls back to the bottom.
        const QPointF viewCenter =
            listView->mapToScene(QPointF(listView->width() / 2.0, listView->height() / 2.0));
        QWheelEvent wheelUp(viewCenter, session.window->mapToGlobal(viewCenter), QPoint(0, 0),
                            QPoint(0, 240), Qt::NoButton, Qt::NoModifier, Qt::NoScrollPhase, false);
        QCoreApplication::sendEvent(session.window, &wheelUp);
        QTRY_VERIFY(!session.bridge->atBottom());
        QVERIFY(!pane->property("stickToBottom").toBool());

        session.bridge->setDraftText(QStringLiteral("Back to bottom"));
        session.bridge->sendCurrentDraft();
        QTRY_VERIFY(pane->property("stickToBottom").toBool());
        QTRY_VERIFY(listView->property("atYEnd").toBool());
        QTRY_VERIFY(session.bridge->atBottom());
    }

    void statusBarAutoHidesAndDismissesTransientErrors() {
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        QQuickItem *statusBar = findItem(session.window, QStringLiteral("statusBar"));
        QQuickItem *contactsLabel =
            findItem(session.window, QStringLiteral("contactsLoadingLabel"));
        QQuickItem *reconnectBtn = findItem(session.window, QStringLiteral("reconnectButton"));
        QQuickItem *noticeLabel = findItem(session.window, QStringLiteral("noticeTextLabel"));
        QQuickItem *activityLabel = findItem(session.window, QStringLiteral("activityTextLabel"));
        QQuickItem *dismissBtn = findItem(session.window, QStringLiteral("dismissStatusButton"));
        QVERIFY(statusBar != nullptr && contactsLabel != nullptr && reconnectBtn != nullptr &&
                noticeLabel != nullptr && activityLabel != nullptr && dismissBtn != nullptr);

        // Connecting initially keeps statusBar visible until kConnected arrives.
        QTRY_VERIFY(statusBar->isVisible() && statusBar->height() > 0.0);

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        QTRY_VERIFY(!statusBar->isVisible());
        QCOMPARE(statusBar->height(), 0.0);

        // Disconnect shows statusBar; reconnecting hides it again.
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kReconnecting{1, 5000}}}});
        QTRY_VERIFY(statusBar->isVisible() && statusBar->height() > 0.0);
        QVERIFY(reconnectBtn->isVisible());

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        QTRY_VERIFY(!statusBar->isVisible());

        // Contacts loading shows statusBar and clears when finished.
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kContactsLoading{true}});
        QTRY_VERIFY(statusBar->isVisible() && contactsLabel->isVisible());
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kContactsLoading{false}});
        QTRY_VERIFY(!statusBar->isVisible());

        // UploadFailed notice shows statusBar and dismissStatusButton clears and hides it.
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kNotice{tapback_ffi::Notice::kUploadFailed}});
        QTRY_VERIFY(statusBar->isVisible() && noticeLabel->isVisible() && dismissBtn->isVisible());
        clickItem(session.window, dismissBtn);
        QTRY_VERIFY(session.bridge->noticeText().isEmpty());
        QTRY_VERIFY(!statusBar->isVisible());

        // Attachment fetching shows statusBar without dismiss button; failure shows dismiss button.
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
            .message_id = 101,
            .index = 0,
            .state = tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFetching{
                0, std::nullopt}},
        }});
        QTRY_VERIFY(statusBar->isVisible() && activityLabel->isVisible());
        QVERIFY(!dismissBtn->isVisible());

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kAttachment{
            .message_id = 101,
            .index = 0,
            .state =
                tapback_ffi::AttachmentState{tapback_ffi::AttachmentState::kFailed{"read timeout"}},
        }});
        QTRY_VERIFY(statusBar->isVisible() && dismissBtn->isVisible());
        clickItem(session.window, dismissBtn);
        QTRY_VERIFY(session.bridge->activityText().isEmpty());
        QTRY_VERIFY(!statusBar->isVisible());
    }

    void chatListRendersAvatarInitialsAndUpdatesPreview() {
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});

        auto makeChat = [](int64_t id, const std::string &title,
                           std::optional<std::string> preview) {
            return tapback_ffi::ChatView{
                .id = id,
                .guid = "iMessage;-;" + std::to_string(id),
                .title = title,
                .last_message_at = 1797076800000LL,
                .last_message_preview = std::move(preview),
                .unread = false,
                .is_group = false,
                .known_contact = true,
                .search_terms = title,
            };
        };

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{
            makeChat(1, "Alex Example", "First preview line"),
            makeChat(2, "+15555550199", std::nullopt),
        }}});

        QQuickItem *row1 = nullptr;
        QQuickItem *row2 = nullptr;
        QTRY_VERIFY((row1 = findItem(session.window, QStringLiteral("chatRow_1"))) != nullptr &&
                    (row2 = findItem(session.window, QStringLiteral("chatRow_2"))) != nullptr);

        QQuickItem *avatar1 = findAvatarBadge(row1);
        QQuickItem *avatar2 = findAvatarBadge(row2);
        QPointer<QQuickItem> preview1 = findItem(row1, QStringLiteral("chatPreviewLabel"));
        QPointer<QQuickItem> preview2 = findItem(row2, QStringLiteral("chatPreviewLabel"));
        QVERIFY(avatar1 != nullptr && avatar2 != nullptr && preview1 != nullptr &&
                preview2 != nullptr);
        QCOMPARE(avatar1->property("initials").toString(), QStringLiteral("AE"));
        QCOMPARE(avatar2->property("initials").toString(), QStringLiteral("#"));
        QVERIFY(findChildWithText(avatar1, QStringLiteral("AE")) != nullptr);
        QVERIFY(findChildWithText(avatar2, QStringLiteral("#")) != nullptr);
        QCOMPARE(preview1->property("text").toString(), QStringLiteral("First preview line"));
        QCOMPARE(preview2->property("text").toString(), QString());

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{
            makeChat(1, "Alex Example", "Updated preview text"),
            makeChat(2, "+15555550199", "New incoming preview"),
        }}});
        QTRY_VERIFY(preview1 != nullptr && preview1->property("text").toString() ==
                                               QStringLiteral("Updated preview text"));
        QTRY_VERIFY(preview2 != nullptr && preview2->property("text").toString() ==
                                               QStringLiteral("New incoming preview"));
    }

    void inlineSearchCancelDuringInFlightRpcIgnoresLateResults() {
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{{tapback_ffi::ChatView{
            .id = 1,
            .guid = "iMessage;-;+15555550101",
            .title = "Alex Example",
            .last_message_at = 1797076800000LL,
            .last_message_preview = std::nullopt,
            .unread = false,
            .is_group = false,
            .known_contact = true,
            .search_terms = "Alex Example",
        }}}});
        QTRY_COMPARE(session.bridge->chats()->count(), 1);

        QQuickItem *chatListView = findItem(session.window, QStringLiteral("chatListView"));
        QQuickItem *chatSearchField = findItem(session.window, QStringLiteral("chatSearchField"));
        QQuickItem *clearBtn = findItem(session.window, QStringLiteral("clearChatSearchButton"));
        QQuickItem *searchResultsView =
            findItem(session.window, QStringLiteral("searchResultsView"));
        QQuickItem *searchStatusLabel =
            findItem(session.window, QStringLiteral("searchStatusLabel"));
        QVERIFY(chatListView != nullptr && chatSearchField != nullptr && clearBtn != nullptr &&
                searchResultsView != nullptr && searchStatusLabel != nullptr);

        // 1. Esc while SearchMessages RPC is still in flight clears UI and ignores late results.
        QTest::keyClick(session.window, Qt::Key_F, Qt::ControlModifier);
        QTRY_VERIFY(chatSearchField->property("activeFocus").toBool());
        typeText(session.window, QStringLiteral("alpha"));
        QTRY_COMPARE(portPtr->recordedSend().searchQueries.size(), 1);
        QVERIFY(session.bridge->search()->searching());
        QTRY_VERIFY(searchStatusLabel->isVisible());
        QCOMPARE(searchStatusLabel->property("text").toString(), QStringLiteral("Searching…"));

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_COMPARE(chatSearchField->property("text").toString(), QString());
        QVERIFY(!session.bridge->search()->searching());
        QTRY_VERIFY(chatListView->isVisible());
        QTRY_VERIFY(!searchResultsView->isVisible());
        QTRY_COMPARE(portPtr->recordedSend().clearSearchCount, 1);

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kSearchResults{
            .query = "alpha",
            .results = {tapback_ffi::SearchHitView{
                .chat_id = 1,
                .chat_title = "Alex Example",
                .message_id = 500,
                .sender = "Alex Example",
                .from_me = false,
                .text = "Late alpha result",
                .at = 1797076800000LL,
            }},
            .unsupported = false,
            .error = std::nullopt,
        }});
        // FIFO sentinel guarantees handleSearchResults has run on the main thread before asserting.
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kContactsLoading{true}});
        QTRY_VERIFY(session.bridge->contactsLoading());
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kContactsLoading{false}});
        QTRY_VERIFY(!session.bridge->contactsLoading());
        QVERIFY(!session.bridge->search()->searching());
        QCOMPARE(session.bridge->search()->messageHitCount(), 0);
        QCOMPARE(session.bridge->search()->count(), 1);
        QCOMPARE(chatSearchField->property("text").toString(), QString());
        QVERIFY(chatListView->isVisible());
        QVERIFY(!searchResultsView->isVisible());

        // 2. clearChatSearchButton while RPC is in flight clears UI and ignores late results.
        typeText(session.window, QStringLiteral("beta"));
        QTRY_COMPARE(portPtr->recordedSend().searchQueries.size(), 2);
        QVERIFY(session.bridge->search()->searching());
        QTRY_VERIFY(clearBtn->isVisible());

        clickItem(session.window, clearBtn);
        QTRY_COMPARE(chatSearchField->property("text").toString(), QString());
        QVERIFY(!session.bridge->search()->searching());
        QTRY_VERIFY(chatListView->isVisible());
        QTRY_VERIFY(!searchResultsView->isVisible());
        QTRY_COMPARE(portPtr->recordedSend().clearSearchCount, 2);

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kSearchResults{
            .query = "beta",
            .results = {tapback_ffi::SearchHitView{
                .chat_id = 1,
                .chat_title = "Alex Example",
                .message_id = 501,
                .sender = "Alex Example",
                .from_me = false,
                .text = "Late beta result",
                .at = 1797076800000LL,
            }},
            .unsupported = false,
            .error = std::nullopt,
        }});
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kContactsLoading{true}});
        QTRY_VERIFY(session.bridge->contactsLoading());
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kContactsLoading{false}});
        QTRY_VERIFY(!session.bridge->contactsLoading());
        QVERIFY(!session.bridge->search()->searching());
        QCOMPARE(session.bridge->search()->messageHitCount(), 0);
        QCOMPARE(session.bridge->search()->count(), 1);
        QCOMPARE(chatSearchField->property("text").toString(), QString());
        QVERIFY(chatListView->isVisible());
        QVERIFY(!searchResultsView->isVisible());
    }

    void conversationPolishHeaderLoadOlderGroupingStandalonePhotoReactionsAndComposePill() {
        QTemporaryDir imgDir;
        QVERIFY(imgDir.isValid());
        QImage photoImg(32, 24, QImage::Format_ARGB32);
        photoImg.fill(Qt::darkCyan);
        const QString photoPath = imgDir.filePath(QStringLiteral("standalone.png"));
        QVERIFY(photoImg.save(photoPath, "PNG"));

        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        constexpr qint64 baseMs = 1797076800000LL;
        auto makeMsg = [](int id, bool fromMe, qint64 offsetSec, const std::string &text,
                          std::vector<tapback_ffi::ReactionCount> reactions = {},
                          std::vector<tapback_ffi::AttachmentView> attachments = {}) {
            return tapback_ffi::MessageView{
                .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{id}},
                .from_me = fromMe,
                .sender = fromMe ? std::nullopt : std::optional<std::string>{"Alex Example"},
                .body = tapback_ffi::Body{tapback_ffi::Body::kText{text}},
                .at = baseMs + offsetSec * 1000,
                .edited = false,
                .reply = std::nullopt,
                .reactions = std::move(reactions),
                .attachments = std::move(attachments),
                .send_state = std::nullopt,
                .delivery = std::nullopt,
                .thread_id = std::nullopt,
                .thread_reply_count = 0,
            };
        };

        const std::vector<tapback_ffi::MessageView> msgs{
            makeMsg(1, true, 0, "Outgoing cluster start"),
            makeMsg(2, true, 20, "Outgoing cluster middle"),
            makeMsg(3, true, 40, "Outgoing cluster end",
                    {tapback_ffi::ReactionCount{.kind = "like", .count = 1, .mine = false}}),
            makeMsg(4, false, 1000, "Incoming cluster start"),
            makeMsg(5, false, 1030, "Incoming cluster end"),
            makeMsg(6, false, 2000, "",
                    {tapback_ffi::ReactionCount{.kind = "love", .count = 1, .mine = true}},
                    {tapback_ffi::AttachmentView{
                        .kind = tapback_ffi::AttachmentKind::kPhoto,
                        .name = "standalone.png",
                        .bytes = 128,
                        .preview = tapback_ffi::PreviewState{tapback_ffi::PreviewState::kReady{
                            photoPath.toStdString()}},
                    }}),
        };

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Weekend plans",
                .is_group = true,
                .messages = msgs,
                .has_older = true,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});

        QTRY_COMPARE(session.bridge->messages()->count(), 6);

        // 1. loadOlderButton lives in messageListView.header and triggers kLoadOlder on click.
        QQuickItem *listView = findItem(session.window, QStringLiteral("messageListView"));
        QVERIFY(listView != nullptr);
        QVERIFY(findItem(session.window, QStringLiteral("loadOlderBanner")) == nullptr);
        QQuickItem *headerItem = listView->property("headerItem").value<QQuickItem *>();
        QVERIFY(headerItem != nullptr);
        QQuickItem *loadOlderBtn = findItem(headerItem, QStringLiteral("loadOlderButton"));
        QVERIFY(loadOlderBtn != nullptr);
        QTRY_VERIFY(loadOlderBtn->isVisible());
        QMetaObject::invokeMethod(listView, "positionViewAtBeginning");
        QTRY_VERIFY(loadOlderBtn->mapToScene(QPointF(0.0, 0.0)).y() >=
                    listView->mapToScene(QPointF(0.0, 0.0)).y());
        clickItem(session.window, loadOlderBtn);
        QTRY_COMPARE(portPtr->recordedSend().loadOlderCount, 1);

        // 2. Grouped bubbles share cluster radii, tail visibility, sender visibility, and hide
        //    per-message timestamps.
        QQuickItem *b1 = nullptr;
        QQuickItem *b2 = nullptr;
        QQuickItem *b3 = nullptr;
        QQuickItem *b4 = nullptr;
        QQuickItem *b5 = nullptr;
        QQuickItem *b6 = nullptr;
        QTRY_VERIFY(
            (b1 = findItem(session.window, QStringLiteral("messageBubble_row_1"))) != nullptr &&
            (b2 = findItem(session.window, QStringLiteral("messageBubble_row_2"))) != nullptr &&
            (b3 = findItem(session.window, QStringLiteral("messageBubble_row_3"))) != nullptr &&
            (b4 = findItem(session.window, QStringLiteral("messageBubble_row_4"))) != nullptr &&
            (b5 = findItem(session.window, QStringLiteral("messageBubble_row_5"))) != nullptr &&
            (b6 = findItem(session.window, QStringLiteral("messageBubble_row_6"))) != nullptr);

        auto bubbleRect = [](QQuickItem *b) { return findItem(b, QStringLiteral("bubbleRect")); };
        auto tail = [](QQuickItem *b) { return findItem(b, QStringLiteral("bubbleTail")); };
        auto timeHeader = [](QQuickItem *b) {
            return findItem(b, QStringLiteral("timeHeaderLabel"));
        };
        auto footer = [](QQuickItem *b) { return findItem(b, QStringLiteral("footerRow")); };
        auto senderLbl = [](QQuickItem *b) { return findItem(b, QStringLiteral("senderLabel")); };

        QVERIFY(timeHeader(b1)->isVisible());
        QVERIFY(!timeHeader(b2)->isVisible());
        QVERIFY(!timeHeader(b3)->isVisible());
        QVERIFY(timeHeader(b4)->isVisible());
        QVERIFY(!timeHeader(b5)->isVisible());
        for (QQuickItem *b : {b1, b2, b3, b4, b5, b6}) {
            QVERIFY(!footer(b)->isVisible());
        }

        QCOMPARE(bubbleRect(b1)->property("topRightRadius").toReal(), 17.0);
        QCOMPARE(bubbleRect(b1)->property("bottomRightRadius").toReal(), 5.0);
        QCOMPARE(bubbleRect(b2)->property("topRightRadius").toReal(), 5.0);
        QCOMPARE(bubbleRect(b2)->property("bottomRightRadius").toReal(), 5.0);
        QCOMPARE(bubbleRect(b3)->property("topRightRadius").toReal(), 5.0);
        QCOMPARE(bubbleRect(b3)->property("bottomRightRadius").toReal(), 17.0);
        QVERIFY(!tail(b1)->isVisible());
        QVERIFY(!tail(b2)->isVisible());
        QVERIFY(tail(b3)->isVisible());

        QVERIFY(senderLbl(b4)->isVisible());
        QVERIFY(!senderLbl(b5)->isVisible());
        QCOMPARE(bubbleRect(b4)->property("topLeftRadius").toReal(), 17.0);
        QCOMPARE(bubbleRect(b4)->property("bottomLeftRadius").toReal(), 5.0);
        QCOMPARE(bubbleRect(b5)->property("topLeftRadius").toReal(), 5.0);
        QCOMPARE(bubbleRect(b5)->property("bottomLeftRadius").toReal(), 17.0);
        QVERIFY(!tail(b4)->isVisible());
        QVERIFY(tail(b5)->isVisible());

        // 3. Standalone photo renders standalonePhotoCard without bubbleRect or tail.
        QQuickItem *photoCard6 = findItem(b6, QStringLiteral("standalonePhotoCard"));
        QQuickItem *photoImg6 = findItem(b6, QStringLiteral("attachmentPreviewImage"));
        QVERIFY(photoCard6 != nullptr && photoImg6 != nullptr);
        QTRY_VERIFY(photoCard6->isVisible());
        QVERIFY(!bubbleRect(b6)->isVisible());
        QVERIFY(!tail(b6)->isVisible());
        QTRY_COMPARE(photoImg6->property("status").toInt(), 1);

        // 4. reactionsFlow overlaps the top edge of both text bubble and standalonePhotoCard.
        auto verifyReactionsOverlapTop = [](QQuickItem *bubble, QQuickItem *targetBox) {
            QQuickItem *flow = findItem(bubble, QStringLiteral("reactionsFlow"));
            QVERIFY(flow != nullptr);
            QTRY_VERIFY(flow->isVisible() && flow->height() > 0.0);
            const qreal flowTop = flow->mapToScene(QPointF(0.0, 0.0)).y();
            const qreal flowBottom = flow->mapToScene(QPointF(0.0, flow->height())).y();
            const qreal boxTop = targetBox->mapToScene(QPointF(0.0, 0.0)).y();
            QVERIFY(flowTop < boxTop);
            QVERIFY(flowBottom > boxTop);
        };
        verifyReactionsOverlapTop(b3, bubbleRect(b3));
        verifyReactionsOverlapTop(b6, photoCard6);

        // 5. Pill ComposeBar + circular attachButton (+) + circular sendButton (↑) send drafts
        //    and attachments.
        QQuickItem *composePill = findItem(session.window, QStringLiteral("composePill"));
        QQuickItem *attachBtn = findItem(session.window, QStringLiteral("attachButton"));
        QQuickItem *sendBtn = findItem(session.window, QStringLiteral("sendButton"));
        QQuickItem *composeArea = findItem(session.window, QStringLiteral("composeTextArea"));
        QVERIFY(composePill != nullptr && attachBtn != nullptr && sendBtn != nullptr &&
                composeArea != nullptr);
        QCOMPARE(composePill->property("radius").toReal(), 18.0);
        QCOMPARE(attachBtn->width(), attachBtn->height());
        QCOMPARE(sendBtn->width(), sendBtn->height());
        QCOMPARE(
            attachBtn->property("background").value<QQuickItem *>()->property("radius").toReal(),
            attachBtn->width() / 2.0);
        QCOMPARE(sendBtn->property("background").value<QQuickItem *>()->property("radius").toReal(),
                 sendBtn->width() / 2.0);
        QCOMPARE(
            attachBtn->property("contentItem").value<QQuickItem *>()->property("text").toString(),
            QStringLiteral("+"));
        QCOMPARE(
            sendBtn->property("contentItem").value<QQuickItem *>()->property("text").toString(),
            QStringLiteral("↑"));
        QVERIFY(!sendBtn->isEnabled());

        clickItem(session.window, composeArea);
        QTRY_VERIFY(composeArea->property("activeFocus").toBool());
        typeText(session.window, QStringLiteral("Sent via pill"));
        QTRY_VERIFY(sendBtn->isEnabled());
        clickItem(session.window, sendBtn);
        QTRY_COMPARE(portPtr->recordedSend().sentTexts,
                     QList<QString>{QStringLiteral("Sent via pill")});
        QTRY_VERIFY(!sendBtn->isEnabled());

        QVERIFY(session.bridge->stageAttachmentUrl(QUrl::fromLocalFile(photoPath)));
        QTRY_VERIFY(sendBtn->isEnabled());
        clickItem(session.window, sendBtn);
        QTRY_COMPARE(portPtr->recordedSend().sentAttachmentCount, 1);
        QTRY_VERIFY(!sendBtn->isEnabled());

        // 6. Bordered search-matched bubbles suppress bubbleTail and restore it when cleared.
        QQuickItem *flow3 = findItem(b3, QStringLiteral("reactionsFlow"));
        QVERIFY(flow3 != nullptr);
        const qreal singleRowReactionsHeight = flow3->height();

        session.bridge->openSearchHit(1, 3, baseMs + 40 * 1000, QStringLiteral("cluster end"));
        QTRY_VERIFY(b3->property("isCurrentSearchMatch").toBool());
        QTRY_VERIFY(!tail(b3)->isVisible());
        session.bridge->clearSearchHighlight();
        QTRY_VERIFY(!b3->property("isCurrentSearchMatch").toBool());
        QTRY_VERIFY(tail(b3)->isVisible());

        // 7. Many distinct reactions wrap within bubbleContainer width without overflowing.
        std::vector<tapback_ffi::ReactionCount> manyReactions;
        manyReactions.reserve(20);
        for (int i = 0; i < 20; ++i) {
            manyReactions.push_back(tapback_ffi::ReactionCount{
                .kind = "👍",
                .count = static_cast<uint64_t>(10 + i),
                .mine = (i == 0),
            });
        }
        std::vector<tapback_ffi::MessageView> crowdedMsgs = msgs;
        crowdedMsgs[2].reactions = manyReactions;
        crowdedMsgs[4].reactions = manyReactions;
        session.settings->setWindowTextSize(18.0);
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Weekend plans",
                .is_group = true,
                .messages = crowdedMsgs,
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});
        QMetaObject::invokeMethod(listView, "positionViewAtBeginning");

        auto verifyReactionsBounded = [singleRowReactionsHeight](QQuickItem *bubble) {
            QQuickItem *flow = findItem(bubble, QStringLiteral("reactionsFlow"));
            QVERIFY(flow != nullptr);
            QQuickItem *container = flow->parentItem();
            QVERIFY(container != nullptr);
            QTRY_VERIFY(flow->isVisible() && container->width() > 0.0);
            QTRY_VERIFY(flow->height() > singleRowReactionsHeight);
            QVERIFY(flow->width() <= container->width() + 0.5);
            QVERIFY(flow->x() >= -0.5);
            QVERIFY(flow->x() + flow->width() <= container->width() + 0.5);
        };
        QTRY_VERIFY(
            (b3 = findItem(session.window, QStringLiteral("messageBubble_row_3"))) != nullptr &&
            (b5 = findItem(session.window, QStringLiteral("messageBubble_row_5"))) != nullptr);
        verifyReactionsBounded(b3);
        verifyReactionsBounded(b5);

        // 8. Bottom footer spacer keeps a visible gap below the latest message when overflowing.
        session.window->resize(800, 440);
        QTRY_VERIFY(listView->property("contentHeight").toReal() > listView->height() + 10.0);
        QMetaObject::invokeMethod(listView, "positionViewAtEnd");
        QTRY_VERIFY(listView->property("atYEnd").toBool());
        QQuickItem *bottomSpacer = findItem(listView, QStringLiteral("messageListBottomSpacer"));
        QVERIFY(bottomSpacer != nullptr);
        QVERIFY(bottomSpacer->height() >= 12.0);
        QTRY_VERIFY((b6 = findItem(session.window, QStringLiteral("messageBubble_row_6"))) !=
                    nullptr);
        const qreal b6Bottom = b6->mapToScene(QPointF(0.0, b6->height())).y();
        const qreal spacerTop = bottomSpacer->mapToScene(QPointF(0.0, 0.0)).y();
        const qreal spacerBottom =
            bottomSpacer->mapToScene(QPointF(0.0, bottomSpacer->height())).y();
        const qreal listBottom = listView->mapToScene(QPointF(0.0, listView->height())).y();
        QVERIFY(std::abs(spacerTop - b6Bottom) <= 2.0);
        QVERIFY(std::abs(listBottom - spacerBottom) <= 2.0);
        QVERIFY(listBottom - b6Bottom >= 12.0);
        QVERIFY(listBottom - b6Bottom <= bottomSpacer->height() + 4.0);
    }

    void smoothWheelScrollingDirectionAndGlide() {
        static QStringList warnings;
        static QtMessageHandler prevHandler = nullptr;
        warnings.clear();
        prevHandler = qInstallMessageHandler(
            [](QtMsgType type, const QMessageLogContext &ctx, const QString &msg) {
                if (type == QtWarningMsg || type == QtCriticalMsg) {
                    warnings.append(msg);
                }
                if (prevHandler) {
                    prevHandler(type, ctx, msg);
                }
            });
        const auto restoreHandler = qScopeGuard([] { qInstallMessageHandler(prevHandler); });

        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});

        std::vector<tapback_ffi::ChatView> chats;
        chats.reserve(30);
        for (int i = 1; i <= 30; ++i) {
            chats.push_back(tapback_ffi::ChatView{
                .id = i,
                .guid = "iMessage;-;+155555501" + std::to_string(i),
                .title = "Contact " + std::to_string(i),
                .last_message_at = 1797076800000LL - static_cast<int64_t>(i) * 60000,
                .last_message_preview = "Preview message " + std::to_string(i),
                .unread = false,
                .is_group = false,
                .known_contact = true,
                .search_terms = "Contact " + std::to_string(i),
            });
        }
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kChats{chats}});

        constexpr qint64 baseMs = 1797076800000LL;
        std::vector<tapback_ffi::MessageView> msgs;
        msgs.reserve(60);
        for (int i = 1; i <= 60; ++i) {
            const bool fromMe = (i % 2) == 0;
            msgs.push_back(tapback_ffi::MessageView{
                .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{i}},
                .from_me = fromMe,
                .sender = fromMe ? std::nullopt : std::optional<std::string>{"Contact 1"},
                .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Scroll test line " +
                                                                   std::to_string(i)}},
                .at = baseMs + static_cast<int64_t>(i) * 60000,
                .edited = false,
                .reply = std::nullopt,
                .reactions = {},
                .attachments = {},
                .send_state = std::nullopt,
                .delivery = std::nullopt,
                .thread_id = std::nullopt,
                .thread_reply_count = 0,
            });
        }
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Contact 1",
                .is_group = false,
                .messages = msgs,
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});

        QQuickItem *chatListView = findItem(session.window, QStringLiteral("chatListView"));
        QQuickItem *searchResultsView =
            findItem(session.window, QStringLiteral("searchResultsView"));
        QQuickItem *messageListView = findItem(session.window, QStringLiteral("messageListView"));
        QVERIFY(chatListView != nullptr && searchResultsView != nullptr &&
                messageListView != nullptr);

        for (QQuickItem *view : {chatListView, searchResultsView, messageListView}) {
            QCOMPARE(view->property("flickDeceleration").toReal(), 800.0);
            QCOMPARE(view->property("maximumFlickVelocity").toReal(), 5000.0);
        }

        QTRY_COMPARE(chatListView->property("count").toInt(), 30);
        QTRY_VERIFY(chatListView->property("contentHeight").toReal() >
                    chatListView->height() * 2.0);
        QTRY_VERIFY(chatListView->property("atYBeginning").toBool());

        const QPointF chatCenter = chatListView->mapToScene(
            QPointF(chatListView->width() / 2.0, chatListView->height() / 2.0));
        const QPointF chatGlobal = session.window->mapToGlobal(chatCenter);

        // Wheel up at top stays clamped at beginning without flicking.
        QWheelEvent chatUpAtTop(chatCenter, chatGlobal, QPoint(0, 0), QPoint(0, 120), Qt::NoButton,
                                Qt::NoModifier, Qt::NoScrollPhase, false);
        QCoreApplication::sendEvent(session.window, &chatUpAtTop);
        QTest::qWait(50);
        QVERIFY(chatListView->property("atYBeginning").toBool());
        QVERIFY(!chatListView->property("moving").toBool());

        // Discrete wheel down increases contentY smoothly with low-friction glide (> 100 px),
        // and consecutive wheel notches accumulate velocity for an even longer glide.
        const qreal startChatY = chatListView->property("contentY").toReal();
        QWheelEvent chatDown1(chatCenter, chatGlobal, QPoint(0, 0), QPoint(0, -120), Qt::NoButton,
                              Qt::NoModifier, Qt::NoScrollPhase, false);
        QCoreApplication::sendEvent(session.window, &chatDown1);
        QTRY_VERIFY(qAbs(chatListView->property("verticalVelocity").toReal()) > 0.0);
        QWheelEvent chatDown2(chatCenter, chatGlobal, QPoint(0, 0), QPoint(0, -120), Qt::NoButton,
                              Qt::NoModifier, Qt::NoScrollPhase, false);
        QCoreApplication::sendEvent(session.window, &chatDown2);
        QTRY_VERIFY(!chatListView->property("moving").toBool());
        const qreal afterTwoDownY = chatListView->property("contentY").toReal();
        QVERIFY2(afterTwoDownY - startChatY >= 200.0,
                 qPrintable(QStringLiteral("expected accumulated glide >= 200 px, got %1")
                                .arg(afterTwoDownY - startChatY)));

        // Wheel up decreases contentY back toward the top.
        QWheelEvent chatUp1(chatCenter, chatGlobal, QPoint(0, 0), QPoint(0, 120), Qt::NoButton,
                            Qt::NoModifier, Qt::NoScrollPhase, false);
        QCoreApplication::sendEvent(session.window, &chatUp1);
        QTRY_VERIFY(!chatListView->property("moving").toBool());
        const qreal afterUpY = chatListView->property("contentY").toReal();
        QVERIFY2(afterTwoDownY - afterUpY >= 90.0,
                 qPrintable(QStringLiteral("expected wheel up to return >= 90 px, got %1")
                                .arg(afterTwoDownY - afterUpY)));

        // Pixel-delta touchpad events pass straight through to Flickable untouched.
        // Start from mid-list (afterOneDownY) so neither bound blocks scrolling.
        QWheelEvent chatDownMid(chatCenter, chatGlobal, QPoint(0, 0), QPoint(0, -120), Qt::NoButton,
                                Qt::NoModifier, Qt::NoScrollPhase, false);
        QCoreApplication::sendEvent(session.window, &chatDownMid);
        QTRY_VERIFY(!chatListView->property("moving").toBool());
        const qreal midY = chatListView->property("contentY").toReal();
        QVERIFY(midY >= 100.0);

        QPointingDevice touchpad(
            QStringLiteral("test-touchpad"), 1, QInputDevice::DeviceType::TouchPad,
            QPointingDevice::PointerType::Finger,
            QInputDevice::Capability::Position | QInputDevice::Capability::PixelScroll |
                QInputDevice::Capability::Scroll,
            2, 0);
        QWheelEvent tp1(chatCenter, chatGlobal, QPoint(0, 0), QPoint(0, 0), Qt::NoButton,
                        Qt::NoModifier, Qt::ScrollBegin, false, Qt::MouseEventSynthesizedBySystem,
                        &touchpad);
        tp1.setTimestamp(1000);
        QCoreApplication::sendEvent(session.window, &tp1);
        QTest::qWait(25);
        QWheelEvent tp2(chatCenter, chatGlobal, QPoint(0, -60), QPoint(0, -120), Qt::NoButton,
                        Qt::NoModifier, Qt::ScrollUpdate, false, Qt::MouseEventSynthesizedBySystem,
                        &touchpad);
        tp2.setTimestamp(1025);
        QCoreApplication::sendEvent(session.window, &tp2);
        QTest::qWait(25);
        QWheelEvent tp3(chatCenter, chatGlobal, QPoint(0, -60), QPoint(0, -120), Qt::NoButton,
                        Qt::NoModifier, Qt::ScrollUpdate, false, Qt::MouseEventSynthesizedBySystem,
                        &touchpad);
        tp3.setTimestamp(1050);
        QCoreApplication::sendEvent(session.window, &tp3);
        QTest::qWait(25);
        QWheelEvent tp4(chatCenter, chatGlobal, QPoint(0, -60), QPoint(0, -120), Qt::NoButton,
                        Qt::NoModifier, Qt::ScrollUpdate, false, Qt::MouseEventSynthesizedBySystem,
                        &touchpad);
        tp4.setTimestamp(1075);
        QCoreApplication::sendEvent(session.window, &tp4);
        QTest::qWait(25);
        QWheelEvent tp5(chatCenter, chatGlobal, QPoint(0, 0), QPoint(0, 0), Qt::NoButton,
                        Qt::NoModifier, Qt::ScrollEnd, false, Qt::MouseEventSynthesizedBySystem,
                        &touchpad);
        tp5.setTimestamp(1100);
        QCoreApplication::sendEvent(session.window, &tp5);
        QTRY_VERIFY(chatListView->property("contentY").toReal() > midY + 10.0);
        QTRY_VERIFY(!chatListView->property("moving").toBool());
        QTRY_VERIFY(!chatListView->property("moving").toBool());

        // Verify messageListView wheel sign convention and glide from bottom as well.
        QTRY_COMPARE(messageListView->property("count").toInt(), 60);
        QTRY_VERIFY(messageListView->property("contentHeight").toReal() >
                    messageListView->height() * 2.0);
        QTRY_VERIFY(messageListView->property("atYEnd").toBool());
        const qreal bottomMsgY = messageListView->property("contentY").toReal();

        const QPointF msgCenter = messageListView->mapToScene(
            QPointF(messageListView->width() / 2.0, messageListView->height() / 2.0));
        const QPointF msgGlobal = session.window->mapToGlobal(msgCenter);

        QWheelEvent msgUp(msgCenter, msgGlobal, QPoint(0, 0), QPoint(0, 120), Qt::NoButton,
                          Qt::NoModifier, Qt::NoScrollPhase, false);
        QCoreApplication::sendEvent(session.window, &msgUp);
        QTRY_VERIFY(!messageListView->property("moving").toBool());
        const qreal afterMsgUpY = messageListView->property("contentY").toReal();
        QVERIFY2(bottomMsgY - afterMsgUpY >= 100.0,
                 qPrintable(QStringLiteral("expected messageListView glide up >= 100 px, got %1")
                                .arg(bottomMsgY - afterMsgUpY)));

        QWheelEvent msgDown(msgCenter, msgGlobal, QPoint(0, 0), QPoint(0, -120), Qt::NoButton,
                            Qt::NoModifier, Qt::NoScrollPhase, false);
        QCoreApplication::sendEvent(session.window, &msgDown);
        QTRY_VERIFY(!messageListView->property("moving").toBool());
        const qreal afterMsgDownY = messageListView->property("contentY").toReal();
        QVERIFY2(afterMsgDownY - afterMsgUpY >= 90.0,
                 qPrintable(QStringLiteral("expected messageListView glide down >= 90 px, got %1")
                                .arg(afterMsgDownY - afterMsgUpY)));

        QVERIFY2(warnings.isEmpty(), qPrintable(QStringLiteral("Unexpected Qt/QML warnings: %1")
                                                    .arg(warnings.join(QStringLiteral(" | ")))));
    }

    void clickingBlankConversationSpaceFocusesComposeWithoutStealingSelection() {
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        constexpr qint64 baseMs = 1797076800000LL;
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = {tapback_ffi::MessageView{
                    .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{1}},
                    .from_me = true,
                    .sender = std::nullopt,
                    .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Short outgoing message"}},
                    .at = baseMs,
                    .edited = false,
                    .reply = std::nullopt,
                    .reactions = {},
                    .attachments = {},
                    .send_state = std::nullopt,
                    .delivery = std::nullopt,
                    .thread_id = std::nullopt,
                    .thread_reply_count = 0,
                }},
                .has_older = true,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});

        QQuickItem *chatSearchField = findItem(session.window, QStringLiteral("chatSearchField"));
        QQuickItem *composeArea = findItem(session.window, QStringLiteral("composeTextArea"));
        QQuickItem *messageListView = findItem(session.window, QStringLiteral("messageListView"));
        QQuickItem *bubble1 = nullptr;
        QTRY_VERIFY((bubble1 = findItem(session.window, QStringLiteral("messageBubble_row_1"))) !=
                    nullptr);
        QVERIFY(chatSearchField != nullptr && composeArea != nullptr && messageListView != nullptr);

        // 1. Clicking empty area below messages in messageListView focuses composeTextArea.
        clickItem(session.window, chatSearchField);
        QTRY_VERIFY(chatSearchField->property("activeFocus").toBool());
        QVERIFY(!composeArea->property("activeFocus").toBool());

        const QPoint blankListPt = messageListView
                                       ->mapToScene(QPointF(messageListView->width() / 2.0,
                                                            messageListView->height() - 24.0))
                                       .toPoint();
        QTest::mouseClick(session.window, Qt::LeftButton, Qt::NoModifier, blankListPt);
        QTRY_VERIFY(composeArea->property("activeFocus").toBool());

        // 2. Clicking blank horizontal space beside an outgoing bubble focuses composeTextArea.
        clickItem(session.window, chatSearchField);
        QTRY_VERIFY(chatSearchField->property("activeFocus").toBool());
        QVERIFY(!composeArea->property("activeFocus").toBool());

        const QPoint besideBubblePt =
            bubble1->mapToScene(QPointF(20.0, bubble1->height() / 2.0)).toPoint();
        QTest::mouseClick(session.window, Qt::LeftButton, Qt::NoModifier, besideBubblePt);
        QTRY_VERIFY(composeArea->property("activeFocus").toBool());

        // 3. Dragging across bodyTextEdit selects text without stealing focus to composeTextArea.
        QQuickItem *bodyEdit = findItem(bubble1, QStringLiteral("bodyTextEdit"));
        QVERIFY(bodyEdit != nullptr);
        QTRY_VERIFY(bodyEdit->width() > 20.0 && bodyEdit->height() > 8.0);
        const QPoint dragStart =
            bodyEdit->mapToScene(QPointF(4.0, bodyEdit->height() / 2.0)).toPoint();
        const QPoint dragEnd =
            bodyEdit->mapToScene(QPointF(bodyEdit->width() - 4.0, bodyEdit->height() / 2.0))
                .toPoint();
        QTest::mousePress(session.window, Qt::LeftButton, Qt::NoModifier, dragStart);
        QTest::mouseMove(session.window, dragEnd);
        QTest::mouseRelease(session.window, Qt::LeftButton, Qt::NoModifier, dragEnd);
        QTRY_VERIFY(!bodyEdit->property("selectedText").toString().isEmpty());
        QVERIFY(!composeArea->property("activeFocus").toBool());

        // 4. loadOlderButton and searchMatchBar still trigger without shifting focus to compose.
        QQuickItem *headerItem = messageListView->property("headerItem").value<QQuickItem *>();
        QVERIFY(headerItem != nullptr);
        QQuickItem *loadOlderBtn = findItem(headerItem, QStringLiteral("loadOlderButton"));
        QVERIFY(loadOlderBtn != nullptr);
        QTRY_VERIFY(loadOlderBtn->isVisible());
        clickItem(session.window, loadOlderBtn);
        QTRY_COMPARE(portPtr->recordedSend().loadOlderCount, 1);
        QVERIFY(!composeArea->property("activeFocus").toBool());

        session.bridge->openSearchHit(1, 1, baseMs, QStringLiteral("Short"));
        QQuickItem *searchMatchBar = findItem(session.window, QStringLiteral("searchMatchBar"));
        QQuickItem *clearMatchBtn = findItem(session.window, QStringLiteral("clearSearchButton"));
        QVERIFY(searchMatchBar != nullptr && clearMatchBtn != nullptr);
        QTRY_VERIFY(searchMatchBar->isVisible());
        clickItem(session.window, clearMatchBtn);
        QTRY_VERIFY(!searchMatchBar->isVisible());
        QVERIFY(!composeArea->property("activeFocus").toBool());

        // 5. Clicking directEmptyPlaceholder in an empty direct chat focuses composeTextArea.
        portPtr->pushEvent(tapback_ffi::Event{
            tapback_ffi::Event::kDirectConversation{tapback_ffi::DirectConversationView{
                .to = "+15555550199",
                .messages = {},
                .can_send = true,
            }}});
        QQuickItem *directPlaceholder =
            findItem(session.window, QStringLiteral("directEmptyPlaceholder"));
        QVERIFY(directPlaceholder != nullptr);
        QTRY_VERIFY(directPlaceholder->isVisible());

        clickItem(session.window, chatSearchField);
        QTRY_VERIFY(chatSearchField->property("activeFocus").toBool());
        clickItem(session.window, directPlaceholder);
        QTRY_VERIFY(composeArea->property("activeFocus").toBool());

        // 6. Read-only mode never focuses the disabled compose input on blank clicks.
        auto roPort = std::make_unique<StubSessionPort>();
        auto *roPortPtr = roPort.get();
        WindowSession roSession;
        QVERIFY(roSession.openPort(std::move(roPort), true));
        roPortPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        roPortPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = {},
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = false,
            }}});
        QQuickItem *roSearch = findItem(roSession.window, QStringLiteral("chatSearchField"));
        QQuickItem *roList = findItem(roSession.window, QStringLiteral("messageListView"));
        QQuickItem *roCompose = findItem(roSession.window, QStringLiteral("composeTextArea"));
        QVERIFY(roSearch != nullptr && roList != nullptr && roCompose != nullptr);
        QTRY_VERIFY(roList->isVisible());
        clickItem(roSession.window, roSearch);
        QTRY_VERIFY(roSearch->property("activeFocus").toBool());
        clickItem(roSession.window, roList);
        QTest::qWait(50);
        QVERIFY(!roCompose->property("activeFocus").toBool());
    }

    void consecutiveRepliesDeduplicateQuoteAndOpenThreadOverlay() {
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        constexpr qint64 baseMs = 1797076800000LL;
        std::vector<tapback_ffi::MessageView> msgs;
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{1}},
            .from_me = false,
            .sender = std::string("Alex Example"),
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Parent message"}},
            .at = baseMs,
            .edited = false,
            .reply = std::nullopt,
            .reactions = {},
            .attachments = {},
            .send_state = std::nullopt,
            .delivery = std::nullopt,
            .thread_id = std::string("M1"),
            .thread_reply_count = 2,
        });
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{2}},
            .from_me = true,
            .sender = std::nullopt,
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"First reply"}},
            .at = baseMs + 60000,
            .edited = false,
            .reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Parent message"}},
            .reactions = {},
            .attachments = {},
            .send_state = std::nullopt,
            .delivery = std::nullopt,
            .thread_id = std::string("M1"),
            .thread_reply_count = 2,
        });
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{3}},
            .from_me = true,
            .sender = std::nullopt,
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Second reply"}},
            .at = baseMs + 90000,
            .edited = false,
            .reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Parent message"}},
            .reactions = {},
            .attachments = {},
            .send_state = std::nullopt,
            .delivery = std::nullopt,
            .thread_id = std::string("M1"),
            .thread_reply_count = 2,
        });
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = std::move(msgs),
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});

        QQuickItem *messageListView = findItem(session.window, QStringLiteral("messageListView"));
        QVERIFY(messageListView != nullptr);

        QQuickItem *bubble1 = nullptr;
        QQuickItem *bubble2 = nullptr;
        QQuickItem *bubble3 = nullptr;
        QTRY_VERIFY((bubble1 = findItem(messageListView, QStringLiteral("messageBubble_row_1"))) !=
                    nullptr);
        QTRY_VERIFY((bubble2 = findItem(messageListView, QStringLiteral("messageBubble_row_2"))) !=
                    nullptr);
        QTRY_VERIFY((bubble3 = findItem(messageListView, QStringLiteral("messageBubble_row_3"))) !=
                    nullptr);

        QQuickItem *replyStrip2 = findItem(bubble2, QStringLiteral("replyStrip"));
        QQuickItem *replyStrip3 = findItem(bubble3, QStringLiteral("replyStrip"));
        QVERIFY(replyStrip2 != nullptr && replyStrip3 != nullptr);
        QTRY_VERIFY(replyStrip2->isVisible());
        QVERIFY(!replyStrip3->isVisible());

        QQuickItem *footer1 = findItem(bubble1, QStringLiteral("threadFooterButton"));
        QQuickItem *footer2 = findItem(bubble2, QStringLiteral("threadFooterButton"));
        QQuickItem *footer3 = findItem(bubble3, QStringLiteral("threadFooterButton"));
        QVERIFY(footer1 != nullptr && footer2 != nullptr && footer3 != nullptr);
        QTRY_VERIFY(footer1->isVisible());
        QVERIFY(!footer2->isVisible());
        QTRY_VERIFY(footer3->isVisible());
        QVERIFY(footer1->property("text").toString().contains(QStringLiteral("2 replies")));
        QVERIFY(footer3->property("text").toString().contains(QStringLiteral("2 replies")));

        QQuickItem *threadOverlay = findItem(session.window, QStringLiteral("threadOverlay"));
        QVERIFY(threadOverlay != nullptr);
        QVERIFY(!threadOverlay->isVisible());

        clickItem(session.window, footer3);
        QTRY_VERIFY(session.bridge->threadOpen());
        QTRY_VERIFY(threadOverlay->isVisible());

        QQuickItem *threadListView = findItem(threadOverlay, QStringLiteral("threadListView"));
        QQuickItem *missingBanner =
            findItem(threadOverlay, QStringLiteral("threadMissingParentBanner"));
        QVERIFY(threadListView != nullptr && missingBanner != nullptr);
        QTRY_COMPARE(threadListView->property("count").toInt(), 3);
        QVERIFY(!missingBanner->isVisible());

        QQuickItem *threadDivider = nullptr;
        QTRY_VERIFY((threadDivider = findItem(threadListView, QStringLiteral("threadDivider"))) !=
                        nullptr &&
                    threadDivider->isVisible());

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_VERIFY(!session.bridge->threadOpen());
        QTRY_VERIFY(!threadOverlay->isVisible());

        clickItem(session.window, replyStrip2);
        QTRY_VERIFY(session.bridge->threadOpen());
        QTRY_VERIFY(threadOverlay->isVisible());

        QQuickItem *closeButton =
            findItem(threadOverlay, QStringLiteral("threadOverlayCloseButton"));
        QVERIFY(closeButton != nullptr);
        clickItem(session.window, closeButton);
        QTRY_VERIFY(!session.bridge->threadOpen());
        QTRY_VERIFY(!threadOverlay->isVisible());

        // Active search highlights + open ThreadOverlay: first Esc closes overlay without
        // clearing search highlights; second Esc clears search highlights.
        session.bridge->openSearchHit(1, 2, baseMs + 60000, QStringLiteral("reply"));
        QTRY_COMPARE(session.bridge->activeSearchQuery(), QStringLiteral("reply"));
        QTRY_VERIFY(session.bridge->searchMatchCount() > 0);

        clickItem(session.window, footer3);
        QTRY_VERIFY(session.bridge->threadOpen());
        QTRY_VERIFY(threadOverlay->isVisible());

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_VERIFY(!session.bridge->threadOpen());
        QTRY_VERIFY(!threadOverlay->isVisible());
        QCOMPARE(session.bridge->activeSearchQuery(), QStringLiteral("reply"));
        QVERIFY(session.bridge->searchMatchCount() > 0);

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_VERIFY(session.bridge->activeSearchQuery().isEmpty());
        QCOMPARE(session.bridge->searchMatchCount(), 0);
    }

    void threadOverlayShowsMissingParentBannerAndBlocksClickThrough() {
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        constexpr qint64 baseMs = 1797076800000LL;
        std::vector<tapback_ffi::MessageView> msgs;
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{10}},
            .from_me = false,
            .sender = std::string("Alex Example"),
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Orphan reply one"}},
            .at = baseMs,
            .edited = false,
            .reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kUnknown{}},
            .reactions = {},
            .attachments = {},
            .send_state = std::nullopt,
            .delivery = std::nullopt,
            .thread_id = std::string("M404"),
            .thread_reply_count = 2,
        });
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{11}},
            .from_me = true,
            .sender = std::nullopt,
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Orphan reply two"}},
            .at = baseMs + 60000,
            .edited = false,
            .reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kUnknown{}},
            .reactions = {},
            .attachments = {},
            .send_state = std::nullopt,
            .delivery = std::nullopt,
            .thread_id = std::string("M404"),
            .thread_reply_count = 2,
        });
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = std::move(msgs),
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});

        QQuickItem *chatSearchField = findItem(session.window, QStringLiteral("chatSearchField"));
        QQuickItem *composeArea = findItem(session.window, QStringLiteral("composeTextArea"));
        QQuickItem *messageListView = findItem(session.window, QStringLiteral("messageListView"));
        QVERIFY(chatSearchField != nullptr && composeArea != nullptr && messageListView != nullptr);

        QQuickItem *bubble11 = nullptr;
        QTRY_VERIFY((bubble11 = findItem(messageListView,
                                         QStringLiteral("messageBubble_row_11"))) != nullptr);

        clickItem(session.window, chatSearchField);
        QTRY_VERIFY(chatSearchField->property("activeFocus").toBool());
        QVERIFY(!composeArea->property("activeFocus").toBool());

        QQuickItem *footer11 = findItem(bubble11, QStringLiteral("threadFooterButton"));
        QVERIFY(footer11 != nullptr);
        clickItem(session.window, footer11);

        QQuickItem *threadOverlay = findItem(session.window, QStringLiteral("threadOverlay"));
        QVERIFY(threadOverlay != nullptr);
        QTRY_VERIFY(session.bridge->threadOpen());
        QTRY_VERIFY(threadOverlay->isVisible());

        QQuickItem *missingBanner =
            findItem(threadOverlay, QStringLiteral("threadMissingParentBanner"));
        QQuickItem *threadListView = findItem(threadOverlay, QStringLiteral("threadListView"));
        QQuickItem *backdrop = findItem(threadOverlay, QStringLiteral("threadOverlayBackdrop"));
        QVERIFY(missingBanner != nullptr && threadListView != nullptr && backdrop != nullptr);
        QTRY_VERIFY(missingBanner->isVisible());
        QTRY_COMPARE(threadListView->property("count").toInt(), 2);
        QQuickItem *divider = findItem(threadListView, QStringLiteral("threadDivider"));
        QVERIFY(divider == nullptr || !divider->isVisible());

        // Clicking inside the card must not dismiss the overlay.
        clickItem(session.window, missingBanner);
        QTest::qWait(50);
        QVERIFY(session.bridge->threadOpen());
        QVERIFY(threadOverlay->isVisible());

        // Clicking backdrop outside card closes overlay without focusing compose behind it.
        const QPoint backdropCorner = backdrop->mapToScene(QPointF(8.0, 8.0)).toPoint();
        QTest::mouseClick(session.window, Qt::LeftButton, Qt::NoModifier, backdropCorner);
        QTRY_VERIFY(!session.bridge->threadOpen());
        QTRY_VERIFY(!threadOverlay->isVisible());
        QTest::qWait(50);
        QVERIFY(!composeArea->property("activeFocus").toBool());
    }

    void threadOverlayTakesFocusFromComposeAndRespectsModalAndSearchEsc() {
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        constexpr qint64 baseMs = 1797076800000LL;
        std::vector<tapback_ffi::MessageView> msgs;
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{1}},
            .from_me = false,
            .sender = std::string("Alex Example"),
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Parent message"}},
            .at = baseMs,
            .edited = false,
            .reply = std::nullopt,
            .reactions = {},
            .attachments = {},
            .send_state = std::nullopt,
            .delivery = std::nullopt,
            .thread_id = std::string("M1"),
            .thread_reply_count = 1,
        });
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{2}},
            .from_me = true,
            .sender = std::nullopt,
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Threaded reply"}},
            .at = baseMs + 60000,
            .edited = false,
            .reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Parent message"}},
            .reactions = {},
            .attachments = {},
            .send_state = std::nullopt,
            .delivery = std::nullopt,
            .thread_id = std::string("M1"),
            .thread_reply_count = 1,
        });
        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = std::move(msgs),
                .has_older = false,
                .loading_older = false,
                .has_newer = true,
                .loading_newer = false,
                .can_send = true,
            }}});

        QQuickItem *composeArea = findItem(session.window, QStringLiteral("composeTextArea"));
        QQuickItem *messageListView = findItem(session.window, QStringLiteral("messageListView"));
        QQuickItem *threadOverlay = findItem(session.window, QStringLiteral("threadOverlay"));
        QQuickItem *chatSearchField = findItem(session.window, QStringLiteral("chatSearchField"));
        QObject *shortcutsDialog =
            session.window->findChild<QObject *>(QStringLiteral("shortcutsDialog"));
        QObject *attachFileAction =
            session.window->findChild<QObject *>(QStringLiteral("attachFileAction"));
        QObject *findNextAction =
            session.window->findChild<QObject *>(QStringLiteral("findNextAction"));
        QObject *findPrevAction =
            session.window->findChild<QObject *>(QStringLiteral("findPrevAction"));
        QObject *jumpToLatestAction =
            session.window->findChild<QObject *>(QStringLiteral("jumpToLatestAction"));
        QVERIFY(composeArea != nullptr && messageListView != nullptr && threadOverlay != nullptr &&
                chatSearchField != nullptr && shortcutsDialog != nullptr &&
                attachFileAction != nullptr && findNextAction != nullptr &&
                findPrevAction != nullptr && jumpToLatestAction != nullptr);

        QQuickItem *bubble2 = nullptr;
        QTRY_VERIFY((bubble2 = findItem(messageListView, QStringLiteral("messageBubble_row_2"))) !=
                    nullptr);
        QQuickItem *replyStrip2 = findItem(bubble2, QStringLiteral("replyStrip"));
        QVERIFY(replyStrip2 != nullptr);
        QTRY_VERIFY(replyStrip2->isVisible());

        // Turn on search highlights so findNext/findPrev would otherwise be enabled.
        session.bridge->openSearchHit(1, 2, baseMs + 60000, QStringLiteral("reply"));
        QTRY_VERIFY(session.bridge->searchMatchCount() > 0);
        QTRY_VERIFY(attachFileAction->property("enabled").toBool());
        QTRY_VERIFY(findNextAction->property("enabled").toBool());
        QTRY_VERIFY(findPrevAction->property("enabled").toBool());
        QTRY_VERIFY(jumpToLatestAction->property("enabled").toBool());

        // Focus composeTextArea, enter a draft, then open ThreadOverlay via replyStrip.
        clickItem(session.window, composeArea);
        QTRY_VERIFY(composeArea->property("activeFocus").toBool());
        typeText(session.window, QStringLiteral("Do not send this"));
        QTRY_COMPARE(session.bridge->draftText(), QStringLiteral("Do not send this"));

        clickItem(session.window, replyStrip2);
        QTRY_VERIFY(session.bridge->threadOpen());
        QTRY_VERIFY(threadOverlay->isVisible());
        QTRY_VERIFY(!composeArea->property("activeFocus").toBool());
        QVERIFY(!attachFileAction->property("enabled").toBool());
        QVERIFY(!findNextAction->property("enabled").toBool());
        QVERIFY(!findPrevAction->property("enabled").toBool());
        QVERIFY(!jumpToLatestAction->property("enabled").toBool());

        // Pressing Enter while ThreadOverlay is open must not send the hidden draft.
        QTest::keyClick(session.window, Qt::Key_Return);
        QTest::qWait(50);
        QVERIFY(portPtr->recordedSend().sentTexts.isEmpty());
        QCOMPARE(session.bridge->draftText(), QStringLiteral("Do not send this"));

        // Opening ShortcutsDialog on top of ThreadOverlay: first Esc closes ShortcutsDialog only,
        // second Esc closes ThreadOverlay.
        QTest::keyClick(session.window, Qt::Key_F1);
        QTRY_VERIFY(shortcutsDialog->property("opened").toBool());
        QVERIFY(session.bridge->threadOpen());

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_VERIFY(!shortcutsDialog->property("opened").toBool());
        QVERIFY(session.bridge->threadOpen());
        QVERIFY(threadOverlay->isVisible());

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_VERIFY(!session.bridge->threadOpen());
        QTRY_VERIFY(!threadOverlay->isVisible());

        // Re-open ThreadOverlay, focus sidebar search and type query: first Esc clears search
        // text without closing ThreadOverlay; second Esc closes ThreadOverlay.
        clickItem(session.window, replyStrip2);
        QTRY_VERIFY(session.bridge->threadOpen());
        QTRY_VERIFY(threadOverlay->isVisible());

        clickItem(session.window, chatSearchField);
        QTRY_VERIFY(chatSearchField->property("activeFocus").toBool());
        typeText(session.window, QStringLiteral("alex"));
        QTRY_COMPARE(chatSearchField->property("text").toString(), QStringLiteral("alex"));

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_COMPARE(chatSearchField->property("text").toString(), QString());
        QVERIFY(session.bridge->threadOpen());
        QVERIFY(threadOverlay->isVisible());

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_VERIFY(!session.bridge->threadOpen());
        QTRY_VERIFY(!threadOverlay->isVisible());
    }

    void threadOverlayTrackpadScrollUpStaysPinnedWhenLiveReplyArrives() {
        auto port = std::make_unique<StubSessionPort>();
        auto *portPtr = port.get();
        WindowSession session;
        QVERIFY(session.openPort(std::move(port)));

        constexpr qint64 baseMs = 1797076800000LL;
        std::vector<tapback_ffi::MessageView> msgs;
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{1}},
            .from_me = false,
            .sender = std::string("Alex Example"),
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Thread root message"}},
            .at = baseMs,
            .edited = false,
            .reply = std::nullopt,
            .reactions = {},
            .attachments = {},
            .send_state = std::nullopt,
            .delivery = std::nullopt,
            .thread_id = std::string("M1"),
            .thread_reply_count = 30,
        });
        for (int i = 1; i <= 30; ++i) {
            const bool fromMe = (i % 2) == 0;
            msgs.push_back(tapback_ffi::MessageView{
                .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{1 + i}},
                .from_me = fromMe,
                .sender = fromMe ? std::nullopt : std::optional<std::string>{"Alex Example"},
                .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Thread reply number " +
                                                                   std::to_string(i)}},
                .at = baseMs + static_cast<int64_t>(i) * 60000,
                .edited = false,
                .reply =
                    tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Thread root message"}},
                .reactions = {},
                .attachments = {},
                .send_state = std::nullopt,
                .delivery = std::nullopt,
                .thread_id = std::string("M1"),
                .thread_reply_count = 30,
            });
        }

        portPtr->pushEvent(tapback_ffi::Event{tapback_ffi::Event::kLink{
            tapback_ffi::LinkState{tapback_ffi::LinkState::kConnected{}}}});
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = msgs,
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});

        QTRY_COMPARE(session.bridge->messages()->count(), 31);
        session.bridge->openThread(QStringLiteral("M1"));

        QQuickItem *threadOverlay = findItem(session.window, QStringLiteral("threadOverlay"));
        QVERIFY(threadOverlay != nullptr);
        QTRY_VERIFY(threadOverlay->isVisible());

        QQuickItem *threadListView = findItem(threadOverlay, QStringLiteral("threadListView"));
        QVERIFY(threadListView != nullptr);
        QTRY_COMPARE(threadListView->property("count").toInt(), 31);
        QTRY_VERIFY(threadListView->property("contentHeight").toReal() >
                    threadListView->height() * 2.0);
        QTRY_VERIFY(threadListView->property("atYEnd").toBool());
        QTRY_VERIFY(threadListView->property("stickToBottom").toBool());

        const qreal bottomY = threadListView->property("contentY").toReal();
        const QPointF center = threadListView->mapToScene(
            QPointF(threadListView->width() / 2.0, threadListView->height() / 2.0));
        const QPointF globalCenter = session.window->mapToGlobal(center);

        // Trackpad pixel-delta scroll up must clear stickToBottom without relying on dragging.
        QPointingDevice touchpad(
            QStringLiteral("test-thread-touchpad"), 2, QInputDevice::DeviceType::TouchPad,
            QPointingDevice::PointerType::Finger,
            QInputDevice::Capability::Position | QInputDevice::Capability::PixelScroll |
                QInputDevice::Capability::Scroll,
            2, 0);
        QWheelEvent tpBegin(center, globalCenter, QPoint(0, 0), QPoint(0, 0), Qt::NoButton,
                            Qt::NoModifier, Qt::ScrollBegin, false,
                            Qt::MouseEventSynthesizedBySystem, &touchpad);
        tpBegin.setTimestamp(2000);
        QCoreApplication::sendEvent(session.window, &tpBegin);
        QTest::qWait(20);
        for (int step = 1; step <= 4; ++step) {
            QWheelEvent tpUp(center, globalCenter, QPoint(0, 60), QPoint(0, 120), Qt::NoButton,
                             Qt::NoModifier, Qt::ScrollUpdate, false,
                             Qt::MouseEventSynthesizedBySystem, &touchpad);
            tpUp.setTimestamp(2000 + step * 20);
            QCoreApplication::sendEvent(session.window, &tpUp);
            QTest::qWait(20);
        }
        QWheelEvent tpEnd(center, globalCenter, QPoint(0, 0), QPoint(0, 0), Qt::NoButton,
                          Qt::NoModifier, Qt::ScrollEnd, false, Qt::MouseEventSynthesizedBySystem,
                          &touchpad);
        tpEnd.setTimestamp(2100);
        QCoreApplication::sendEvent(session.window, &tpEnd);

        QTRY_VERIFY(!threadListView->property("moving").toBool());
        QTRY_VERIFY(threadListView->property("contentY").toReal() < bottomY - 40.0);
        QVERIFY(!threadListView->property("atYEnd").toBool());
        QVERIFY(!threadListView->property("stickToBottom").toBool());
        const qreal scrolledUpY = threadListView->property("contentY").toReal();

        // A live reply arriving while scrolled up must not snap the overlay back to the bottom.
        for (auto &msg : msgs) {
            msg.thread_reply_count = 31;
        }
        msgs.push_back(tapback_ffi::MessageView{
            .key = tapback_ffi::MessageKey{tapback_ffi::MessageKey::kRow{32}},
            .from_me = false,
            .sender = std::string("Alex Example"),
            .body = tapback_ffi::Body{tapback_ffi::Body::kText{"Live reply while scrolled up"}},
            .at = baseMs + 31 * 60000,
            .edited = false,
            .reply = tapback_ffi::ReplyView{tapback_ffi::ReplyView::kQuote{"Thread root message"}},
            .reactions = {},
            .attachments = {},
            .send_state = std::nullopt,
            .delivery = std::nullopt,
            .thread_id = std::string("M1"),
            .thread_reply_count = 31,
        });
        portPtr->pushEvent(
            tapback_ffi::Event{tapback_ffi::Event::kConversation{tapback_ffi::ConversationView{
                .chat_id = 1,
                .title = "Alex Example",
                .is_group = false,
                .messages = msgs,
                .has_older = false,
                .loading_older = false,
                .has_newer = false,
                .loading_newer = false,
                .can_send = true,
            }}});

        QTRY_COMPARE(threadListView->property("count").toInt(), 32);
        QTest::qWait(80);
        QVERIFY(!threadListView->property("stickToBottom").toBool());
        QVERIFY(!threadListView->property("atYEnd").toBool());
        QVERIFY2(qAbs(threadListView->property("contentY").toReal() - scrolledUpY) < 40.0,
                 qPrintable(QStringLiteral("expected contentY near %1, got %2")
                                .arg(scrolledUpY)
                                .arg(threadListView->property("contentY").toReal())));
    }
};

TAPBACK_OFFSCREEN_TEST_MAIN(WindowTest)
#include "window_test.moc"
