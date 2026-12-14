pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

Rectangle {
    id: root

    required property SessionBridge bridge

    signal openSearchRequested()
    signal openNewChatRequested()

    color: root.palette.window
    clip: true

    ColumnLayout {
        anchors.fill: parent
        spacing: 0

        Rectangle {
            id: headerBar
            Layout.fillWidth: true
            implicitHeight: Math.max(44, headerRow.implicitHeight + 12)
            color: root.palette.window

            RowLayout {
                id: headerRow
                anchors.fill: parent
                anchors.leftMargin: 12
                anchors.rightMargin: 8
                spacing: 4

                Label {
                    text: qsTr("Chats")
                    font.bold: true
                    elide: Text.ElideRight
                    color: root.palette.windowText
                    Layout.fillWidth: true
                    Layout.minimumWidth: 0
                }

                Button {
                    id: newChatButton
                    objectName: "newChatButton"
                    text: "+"
                    flat: true
                    leftPadding: 7
                    rightPadding: 7
                    Accessible.name: qsTr("New chat")
                    ToolTip.visible: hovered
                    ToolTip.text: qsTr("New chat (Ctrl+T)")
                    onClicked: root.openNewChatRequested()
                }

                Button {
                    id: searchChatsButton
                    objectName: "searchChatsButton"
                    text: qsTr("Search")
                    flat: true
                    leftPadding: 7
                    rightPadding: 7
                    ToolTip.visible: hovered
                    ToolTip.text: qsTr("Search messages and chats (Ctrl+F)")
                    onClicked: root.openSearchRequested()
                }

                Button {
                    id: knownFilterButton
                    objectName: "knownFilterButton"
                    text: qsTr("Known")
                    checkable: true
                    checked: root.bridge.knownContactsOnly
                    highlighted: checked
                    flat: !checked
                    leftPadding: 7
                    rightPadding: 7
                    onToggled: root.bridge.setKnownContactsOnly(checked)
                }
            }

            Rectangle {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.bottom: parent.bottom
                height: 1
                color: Qt.alpha(root.palette.text, 0.12)
            }
        }

        Rectangle {
            id: filterBar
            Layout.fillWidth: true
            implicitHeight: Math.max(chatFilterField.implicitHeight, clearChatFilterButton.height) + 12
            color: root.palette.window

            TextField {
                id: chatFilterField
                objectName: "chatFilterField"
                anchors.fill: parent
                anchors.leftMargin: 8
                anchors.rightMargin: 8
                anchors.topMargin: 6
                anchors.bottomMargin: 6
                placeholderText: qsTr("Filter chats…")
                selectByMouse: true
                rightPadding: clearChatFilterButton.visible ? clearChatFilterButton.width + 10 : 8

                Component.onCompleted: {
                    if (text !== root.bridge.chats.filterText) {
                        text = root.bridge.chats.filterText
                    }
                }

                onTextChanged: {
                    if (text !== root.bridge.chats.filterText) {
                        root.bridge.chats.filterText = text
                    }
                }

                Keys.onEscapePressed: (event) => {
                    if (text.length > 0) {
                        root.bridge.chats.filterText = ""
                        event.accepted = true
                    }
                }

                Button {
                    id: clearChatFilterButton
                    objectName: "clearChatFilterButton"
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    anchors.rightMargin: 4
                    width: Math.max(22, implicitHeight)
                    height: Math.max(22, implicitHeight)
                    padding: 0
                    flat: true
                    text: "×"
                    visible: chatFilterField.text.length > 0
                    Accessible.name: qsTr("Clear filter")
                    onClicked: {
                        root.bridge.chats.filterText = ""
                        chatFilterField.forceActiveFocus()
                    }
                }
            }

            Rectangle {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.bottom: parent.bottom
                height: 1
                color: Qt.alpha(root.palette.text, 0.12)
            }
        }

        Connections {
            target: root.bridge

            function onKnownContactsOnlyChanged(): void {
                knownFilterButton.checked = root.bridge.knownContactsOnly
            }
        }

        Connections {
            target: root.bridge.chats

            function onFilterTextChanged(): void {
                if (chatFilterField.text !== root.bridge.chats.filterText) {
                    chatFilterField.text = root.bridge.chats.filterText
                }
            }
        }

        ListView {
            id: chatListView
            objectName: "chatListView"
            Layout.fillWidth: true
            Layout.fillHeight: true
            clip: true
            model: root.bridge.chats
            boundsBehavior: Flickable.StopAtBounds

            ScrollBar.vertical: ScrollBar {
                policy: ScrollBar.AsNeeded
            }

            Label {
                anchors.centerIn: parent
                width: parent.width - 32
                horizontalAlignment: Text.AlignHCenter
                wrapMode: Text.Wrap
                visible: chatListView.count === 0
                color: Qt.alpha(root.palette.windowText, 0.6)
                text: root.bridge.chats.totalCount > 0
                      ? qsTr("No matching chats")
                      : (root.bridge.linkConnected ? qsTr("No chats") : qsTr("Connecting…"))
            }

            delegate: ItemDelegate {
                id: chatDelegate
                objectName: "chatRow_" + Math.trunc(chatId)

                required property double chatId
                required property string title
                required property string timeText
                required property bool unread
                required property bool isGroup
                required property int index

                readonly property bool active: root.bridge.hasActiveChat
                                               && root.bridge.activeChatId === chatId

                width: chatListView.width
                height: 52
                leftPadding: 14
                rightPadding: 14
                topPadding: 6
                bottomPadding: 6
                highlighted: active
                onClicked: root.bridge.openChat(chatId)

                background: Item {
                    Rectangle {
                        anchors.fill: parent
                        anchors.leftMargin: 6
                        anchors.rightMargin: 6
                        anchors.topMargin: 2
                        anchors.bottomMargin: 2
                        radius: 8
                        color: chatDelegate.active
                               ? root.palette.highlight
                               : (chatDelegate.hovered
                                  ? Qt.alpha(root.palette.highlight, 0.14)
                                  : (chatDelegate.isGroup
                                     ? Qt.alpha(root.palette.text, 0.025)
                                     : "transparent"))
                        border.width: !chatDelegate.active && chatDelegate.hovered ? 1 : 0
                        border.color: Qt.alpha(root.palette.highlight, 0.28)
                    }
                }

                contentItem: RowLayout {
                    spacing: 8

                    Item {
                        Layout.preferredWidth: 8
                        Layout.preferredHeight: 8
                        Layout.alignment: Qt.AlignVCenter

                        Rectangle {
                            id: unreadDot
                            objectName: "unreadDot"
                            anchors.fill: parent
                            radius: 4
                            visible: chatDelegate.unread
                            color: chatDelegate.active
                                   ? root.palette.highlightedText
                                   : root.palette.highlight
                        }
                    }

                    Label {
                        id: chatTitleLabel
                        objectName: "chatTitleLabel"
                        text: chatDelegate.title
                        font.bold: chatDelegate.unread
                        elide: Text.ElideRight
                        color: chatDelegate.active
                               ? root.palette.highlightedText
                               : root.palette.windowText
                        Layout.fillWidth: true
                        Layout.minimumWidth: 0
                    }

                    Rectangle {
                        visible: chatDelegate.isGroup
                        radius: 4
                        color: chatDelegate.active
                               ? Qt.alpha(root.palette.highlightedText, 0.2)
                               : Qt.alpha(root.palette.text, 0.08)
                        implicitWidth: groupTagLabel.implicitWidth + 10
                        implicitHeight: groupTagLabel.implicitHeight + 4
                        Layout.alignment: Qt.AlignVCenter

                        Label {
                            id: groupTagLabel
                            anchors.centerIn: parent
                            text: qsTr("Group")
                            font.pointSize: Math.max(8, chatTitleLabel.font.pointSize * 0.82)
                            color: chatDelegate.active
                                   ? root.palette.highlightedText
                                   : Qt.alpha(root.palette.windowText, 0.72)
                        }
                    }

                    Label {
                        id: chatTimeLabel
                        objectName: "chatTimeLabel"
                        text: chatDelegate.timeText
                        font.pointSize: Math.max(8, chatTitleLabel.font.pointSize * 0.86)
                        opacity: chatDelegate.active ? 0.9 : 0.68
                        color: chatDelegate.active
                               ? root.palette.highlightedText
                               : root.palette.windowText
                    }
                }
            }
        }
    }
}
