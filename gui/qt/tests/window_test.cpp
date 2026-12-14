#include "chats_model.h"
#include "ffi_session_port.h"
#include "formatters.h"
#include "messages_model.h"
#include "offscreen_main.h"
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
#include <QPoint>
#include <QPointer>
#include <QQmlApplicationEngine>
#include <QQuickItem>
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

    void send(tapback_ffi::Action) override {}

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

    AttachmentInspectResult inspectAttachment(const std::string &) override {
        return {std::nullopt, QStringLiteral("attachment inspection unavailable")};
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
    std::mutex mutex_;
    std::condition_variable cv_;
    std::deque<tapback_ffi::Event> events_;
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

        // Clicking chat 1 opens the conversation and renders bubbles, day divider, quote,
        // reactions, and delivery receipt.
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

        QQuickItem *bubble102 = nullptr;
        QQuickItem *bubble103 = nullptr;
        QTRY_VERIFY((bubble102 = findItem(session.window,
                                          QStringLiteral("messageBubble_row_102"))) != nullptr &&
                    (bubble103 = findItem(session.window,
                                          QStringLiteral("messageBubble_row_103"))) != nullptr);

        QQuickItem *dayHeader102 = findItem(bubble102, QStringLiteral("dayHeaderLabel"));
        QVERIFY(dayHeader102 != nullptr);
        QTRY_VERIFY(dayHeader102->isVisible());
        QVERIFY(!dayHeader102->property("text").toString().isEmpty());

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

        QQuickItem *activityLabel = findItem(session.window, QStringLiteral("activityTextLabel"));
        QVERIFY(activityLabel != nullptr);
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

        QQuickItem *composeScroll = findItem(session.window, QStringLiteral("composeScrollView"));
        QQuickItem *composeArea = findItem(session.window, QStringLiteral("composeTextArea"));
        QVERIFY(composeScroll != nullptr && composeArea != nullptr);
        clickItem(session.window, composeArea);
        QTRY_VERIFY(composeArea->property("activeFocus").toBool());

        // 1. Successful send settles to stored message row 900, and long drafts wrap inside
        //    ScrollView rather than scrolling horizontally.
        const QString wrappedDraft = QStringLiteral(
            "hello from window test with enough words to wrap across multiple lines inside the "
            "compose area without overflowing horizontally");
        typeText(session.window, wrappedDraft);
        QTRY_VERIFY(composeArea->property("lineCount").toInt() > 1);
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

    void sidebarFilterAndUnifiedSearchJump() {
        QTemporaryDir scriptDir;
        QVERIFY(scriptDir.isValid());
        const QString baseScript = qEnvironmentVariable("TAPBACK_FAKE_IMSG_SCRIPT");
        const QString searchScript = scriptDir.filePath(QStringLiteral("search_jump.json"));
        QVERIFY(writeSearchJumpScript(baseScript, searchScript));
        ScopedFakeImsgEnv env(searchScript);

        WindowSession session;
        QVERIFY(session.open(localOptions()));
        // Open chat 1 first so its 50 live-tail messages claim once.messages.history before
        // sidebar filtering changes prefetch targets.
        QVERIFY(openFirstChatAndWait(session, 50, 3));

        QQuickItem *chatListView = findItem(session.window, QStringLiteral("chatListView"));
        QQuickItem *chatFilterField = findItem(session.window, QStringLiteral("chatFilterField"));
        QVERIFY(chatListView != nullptr && chatFilterField != nullptr);
        QCOMPARE(chatListView->property("count").toInt(), 3);

        clickItem(session.window, chatFilterField);
        QTRY_VERIFY(chatFilterField->property("activeFocus").toBool());
        typeText(session.window, QStringLiteral("Weekend"));
        QTRY_COMPARE(session.bridge->chats()->count(), 1);
        QCOMPARE(chatListView->property("count").toInt(), 1);
        QTRY_VERIFY(findItem(session.window, QStringLiteral("chatRow_2")) != nullptr);

        QQuickItem *clearFilterBtn =
            findItem(session.window, QStringLiteral("clearChatFilterButton"));
        QVERIFY(clearFilterBtn != nullptr);
        QTRY_VERIFY(clearFilterBtn->isVisible());
        clickItem(session.window, clearFilterBtn);
        QTRY_COMPARE(session.bridge->chats()->count(), 3);
        QCOMPARE(chatListView->property("count").toInt(), 3);
        QCOMPARE(chatFilterField->property("text").toString(), QString());

        QTest::keyClick(session.window, Qt::Key_F, Qt::ControlModifier);
        QObject *searchDialog =
            session.window->findChild<QObject *>(QStringLiteral("searchDialog"));
        QVERIFY(searchDialog != nullptr);
        QTRY_VERIFY(searchDialog->property("opened").toBool());

        QQuickItem *searchQueryField = findItem(session.window, QStringLiteral("searchQueryField"));
        QQuickItem *searchResultsView =
            findItem(session.window, QStringLiteral("searchResultsView"));
        QVERIFY(searchQueryField != nullptr && searchResultsView != nullptr);
        QTRY_VERIFY(searchQueryField->property("activeFocus").toBool());

        typeText(session.window, QStringLiteral("archived"));
        QTRY_COMPARE(session.bridge->search()->messageHitCount(), 2);
        QCOMPARE(searchResultsView->property("count").toInt(), 2);

        QQuickItem *hitRow0 = nullptr;
        QTRY_VERIFY((hitRow0 = findItem(session.window, QStringLiteral("searchResultRow_0"))) !=
                    nullptr);
        clickItem(session.window, hitRow0);
        QTRY_VERIFY(!searchDialog->property("opened").toBool());

        QTRY_VERIFY(session.bridge->hasActiveChat());
        QCOMPARE(session.bridge->activeChatId(), qint64(1));
        QTRY_VERIFY(session.bridge->hasNewer());
        QTRY_VERIFY(!session.bridge->loadingNewer());
        QTRY_COMPARE(session.bridge->messages()->count(), 21);
        QCOMPARE(session.bridge->activeSearchQuery(), QStringLiteral("archived"));
        QCOMPARE(session.bridge->searchMatchCount(), 21);
        QCOMPARE(session.bridge->currentSearchMatchIndex(), 9);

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

        QTest::keyClick(session.window, Qt::Key_Escape);
        QTRY_VERIFY(session.bridge->activeSearchQuery().isEmpty());
        QCOMPARE(session.bridge->searchMatchCount(), 0);
        QTRY_VERIFY(!hitBubble->property("isCurrentSearchMatch").toBool());
        QTRY_VERIFY(!searchMatchBar->isVisible());
        QVERIFY(jumpBanner->isVisible());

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

    void menuBarFontZoomAndShortcutsDialog() {
        WindowSession session;
        QVERIFY(session.open(localOptions()));
        QTRY_VERIFY(session.bridge->linkConnected());

        QQuickItem *menuBar = findItem(session.window, QStringLiteral("mainMenuBar"));
        QVERIFY(menuBar != nullptr);
        QCOMPARE(menuBar->property("count").toInt(), 5);

        const struct {
            const char *objectName;
            const char *title;
        } expectedMenus[] = {
            {"fileMenu", "File"}, {"editMenu", "Edit"}, {"viewMenu", "View"},
            {"chatMenu", "Chat"}, {"helpMenu", "Help"},
        };
        for (const auto &spec : expectedMenus) {
            QObject *menu =
                session.window->findChild<QObject *>(QString::fromLatin1(spec.objectName));
            QVERIFY(menu != nullptr);
            QCOMPARE(menu->property("title").toString(), QString::fromLatin1(spec.title));
        }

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

        QQuickItem *chatFilterField = findItem(session.window, QStringLiteral("chatFilterField"));
        QQuickItem *clearFilterBtn =
            findItem(session.window, QStringLiteral("clearChatFilterButton"));
        QVERIFY(chatFilterField != nullptr && clearFilterBtn != nullptr);
        clickItem(session.window, chatFilterField);
        typeText(session.window, QStringLiteral("a"));
        QTRY_VERIFY(clearFilterBtn->isVisible());
        const qreal baseClearHeight = clearFilterBtn->height();
        QVERIFY(baseClearHeight >= 22.0);

        session.settings->setWindowTextSize(24);
        QTRY_COMPARE(session.window->property("font").value<QFont>().pointSizeF(), 24.0);
        QTRY_VERIFY(clearFilterBtn->height() > baseClearHeight);
        QCOMPARE(clearFilterBtn->width(), clearFilterBtn->height());
        QTRY_VERIFY(clearFilterBtn->height() <= chatFilterField->height() + 0.5);

        QTest::keyClick(session.window, Qt::Key_0, Qt::ControlModifier);
        QTRY_COMPARE(session.settings->windowTextSize(), initialSize);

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
};

TAPBACK_OFFSCREEN_TEST_MAIN(WindowTest)
#include "window_test.moc"
