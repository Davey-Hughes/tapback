#include "overloaded.h"
#include "tapback_ffi.hpp"

#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdlib>
#include <deque>
#include <fstream>
#include <iostream>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <string_view>
#include <thread>
#include <variant>
#include <vector>

namespace {

constexpr auto kWaitTimeout = std::chrono::seconds(10);

[[noreturn]] void fail(std::string_view message) {
    std::cerr << "bindings_smoke failed: " << message << '\n';
    std::exit(1);
}

void require(bool cond, std::string_view message) {
    if (!cond) {
        fail(message);
    }
}

class EventQueue {
public:
    explicit EventQueue(std::shared_ptr<tapback_ffi::Session> session)
        : session_(std::move(session)), reader_([this]() {
              while (true) {
                  auto event = session_->next_event();
                  const bool has_value = event.has_value();
                  {
                      std::lock_guard lock(mutex_);
                      queue_.push_back(std::move(event));
                  }
                  cv_.notify_one();
                  if (!has_value) {
                      break;
                  }
              }
          }) {}

    ~EventQueue() {
        if (reader_.joinable()) {
            session_->close();
            reader_.join();
        }
    }

    std::optional<tapback_ffi::Event> pop(std::string_view context) {
        std::unique_lock lock(mutex_);
        const bool ready = cv_.wait_for(lock, kWaitTimeout, [this]() { return !queue_.empty(); });
        if (!ready) {
            fail(std::string("timed out waiting for event: ") + std::string(context));
        }
        auto item = std::move(queue_.front());
        queue_.pop_front();
        return item;
    }

    template <typename Pred> void waitUntil(std::string_view what, Pred &&pred) {
        const auto deadline = std::chrono::steady_clock::now() + kWaitTimeout;
        while (true) {
            std::unique_lock lock(mutex_);
            const bool ready = cv_.wait_until(lock, deadline, [this]() { return !queue_.empty(); });
            if (!ready) {
                fail(std::string("timed out waiting for: ") + std::string(what));
            }
            auto item = std::move(queue_.front());
            queue_.pop_front();
            lock.unlock();

            if (!item.has_value()) {
                fail(std::string("session ended unexpectedly while waiting for: ") +
                     std::string(what));
            }
            if (pred(*item)) {
                return;
            }
        }
    }

    void joinReader() {
        if (reader_.joinable()) {
            reader_.join();
        }
    }

private:
    std::shared_ptr<tapback_ffi::Session> session_;
    std::mutex mutex_;
    std::condition_variable cv_;
    std::deque<std::optional<tapback_ffi::Event>> queue_;
    std::thread reader_;
};

std::optional<int64_t> rowId(const tapback_ffi::MessageKey &key) {
    return std::visit(tapback::overloaded{
                          [](const tapback_ffi::MessageKey::kRow &row) -> std::optional<int64_t> {
                              return row.v1;
                          },
                          [](const tapback_ffi::MessageKey::kLocal &) -> std::optional<int64_t> {
                              return std::nullopt;
                          },
                      },
                      key.get_variant());
}

std::optional<std::string> bodyText(const tapback_ffi::Body &body) {
    return std::visit(tapback::overloaded{
                          [](const tapback_ffi::Body::kText &text) -> std::optional<std::string> {
                              return text.v1;
                          },
                          [](const auto &) -> std::optional<std::string> { return std::nullopt; },
                      },
                      body.get_variant());
}

} // namespace

int main() {
    auto session = tapback_ffi::Session::open(tapback_ffi::OpenOptions{
        .host = std::nullopt,
        .local = true,
        .read_only = false,
        .log_path = std::nullopt,
    });
    require(session != nullptr, "Session::open returned null");

    EventQueue events(session);

    events.waitUntil("Link::Connected", [](const tapback_ffi::Event &event) {
        return std::visit(tapback::overloaded{
                              [](const tapback_ffi::Event::kLink &link) {
                                  return std::holds_alternative<tapback_ffi::LinkState::kConnected>(
                                      link.v1.get_variant());
                              },
                              [](const tapback_ffi::Event::kEnded &ended) {
                                  fail("unexpected Ended before Connected: " +
                                       ended.fatal.value_or("no error"));
                                  return false;
                              },
                              [](const auto &) { return false; },
                          },
                          event.get_variant());
    });

    std::vector<tapback_ffi::ChatView> chats;
    events.waitUntil("Chats with 3 synthetic entries", [&chats](const tapback_ffi::Event &event) {
        const auto *ev = std::get_if<tapback_ffi::Event::kChats>(&event.get_variant());
        if (!ev) {
            return false;
        }
        chats = ev->v1;
        return true;
    });
    require(chats.size() == 3, "expected 3 synthetic chats");
    require(chats[0].id == 1 && chats[0].title == "Alex Example" && chats[0].unread &&
                chats[0].known_contact && !chats[0].is_group,
            "unexpected chat 1 metadata");
    require(chats[1].id == 2 && chats[1].title == "Weekend plans" && chats[1].is_group &&
                chats[1].known_contact,
            "unexpected chat 2 metadata");
    require(chats[2].id == 3 && !chats[2].known_contact && !chats[2].is_group,
            "unexpected chat 3 metadata");

    session->send(tapback_ffi::Action{tapback_ffi::Action::kOpenChat{1}});

    tapback_ffi::ConversationView initialConv{0, "", false, {}, false, false, false, false, false};
    events.waitUntil(
        "Conversation for chat 1 with preview ready",
        [&initialConv](const tapback_ffi::Event &event) {
            const auto *ev = std::get_if<tapback_ffi::Event::kConversation>(&event.get_variant());
            if (!ev || !ev->v1.has_value()) {
                return false;
            }
            const auto &conv = *ev->v1;
            if (conv.chat_id != 1 || conv.messages.size() != 3 || !conv.can_send) {
                return false;
            }
            if (conv.messages[2].attachments.empty()) {
                return false;
            }
            const auto &preview = conv.messages[2].attachments[0].preview;
            if (!std::holds_alternative<tapback_ffi::PreviewState::kReady>(preview.get_variant())) {
                return false;
            }
            initialConv = conv;
            return true;
        });

    require(rowId(initialConv.messages[0].key) == 101 &&
                bodyText(initialConv.messages[0].body) == "Are we still on for lunch?",
            "unexpected message 101");
    require(rowId(initialConv.messages[1].key) == 102 &&
                bodyText(initialConv.messages[1].body) == "Yes, noon works." &&
                initialConv.messages[1].reactions.size() == 1,
            "unexpected message 102");
    require(rowId(initialConv.messages[2].key) == 103 &&
                bodyText(initialConv.messages[2].body) == "Here is the menu" &&
                initialConv.messages[2].edited && initialConv.messages[2].reply.has_value(),
            "unexpected message 103");
    const auto &ready = std::get<tapback_ffi::PreviewState::kReady>(
        initialConv.messages[2].attachments[0].preview.get_variant());
    {
        std::ifstream jpeg(ready.v1, std::ios::binary);
        char magic[2] = {};
        require(jpeg.read(magic, 2) && static_cast<unsigned char>(magic[0]) == 0xff &&
                    static_cast<unsigned char>(magic[1]) == 0xd8,
                "expected synthetic sips preview to be a valid JPEG file");
    }

    session->send(tapback_ffi::Action{tapback_ffi::Action::kSendText{"hello from qt"}});

    events.waitUntil("settled echo for hello from qt", [](const tapback_ffi::Event &event) {
        const auto *ev = std::get_if<tapback_ffi::Event::kConversation>(&event.get_variant());
        if (!ev || !ev->v1.has_value()) {
            return false;
        }
        const auto &conv = *ev->v1;
        if (conv.chat_id != 1 || conv.messages.size() != 4) {
            return false;
        }
        const auto &sent = conv.messages.back();
        return rowId(sent.key) == 900 && sent.from_me && !sent.send_state.has_value() &&
               bodyText(sent.body) == "hello from qt";
    });

    session->close();

    events.waitUntil("Event::Ended with no fatal error", [](const tapback_ffi::Event &event) {
        if (const auto *ended = std::get_if<tapback_ffi::Event::kEnded>(&event.get_variant())) {
            require(!ended->fatal.has_value(),
                    "expected clean Ended without fatal error, got: " + ended->fatal.value_or(""));
            return true;
        }
        return false;
    });

    const auto tail = events.pop("nullopt sentinel after Ended");
    require(!tail.has_value(), "expected std::nullopt after Event::Ended");
    events.joinReader();
    require(!session->next_event().has_value(),
            "expected subsequent Session::next_event() to return std::nullopt");

    return 0;
}
