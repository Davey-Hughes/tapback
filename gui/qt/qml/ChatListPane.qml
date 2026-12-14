pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

Rectangle {
    id: root

    required property SessionBridge bridge

    color: root.palette.window
    clip: true

    Rectangle {
        anchors.top: parent.top
        anchors.bottom: parent.bottom
        anchors.right: parent.right
        width: 1
        color: Qt.alpha(root.palette.text, 0.14)
        z: 2
    }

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
                anchors.rightMargin: 10
                spacing: 8

                Label {
                    text: qsTr("Chats")
                    font.bold: true
                    color: root.palette.windowText
                    Layout.fillWidth: true
                }

                Button {
                    id: knownFilterButton
                    objectName: "knownFilterButton"
                    text: qsTr("Known")
                    checkable: true
                    checked: root.bridge.knownContactsOnly
                    highlighted: checked
                    flat: !checked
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
                text: root.bridge.linkConnected ? qsTr("No chats") : qsTr("Connecting…")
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
                height: 48
                highlighted: active
                onClicked: root.bridge.openChat(chatId)

                background: Rectangle {
                    color: chatDelegate.active
                           ? root.palette.highlight
                           : (chatDelegate.hovered
                              ? Qt.alpha(root.palette.highlight, 0.14)
                              : "transparent")

                    Rectangle {
                        anchors.left: parent.left
                        anchors.right: parent.right
                        anchors.bottom: parent.bottom
                        height: 1
                        color: Qt.alpha(root.palette.text, 0.06)
                        visible: !chatDelegate.active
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
                    }

                    Label {
                        id: chatTimeLabel
                        objectName: "chatTimeLabel"
                        text: chatDelegate.timeText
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
