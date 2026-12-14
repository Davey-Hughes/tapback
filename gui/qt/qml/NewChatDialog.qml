pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

Dialog {
    id: root
    objectName: "newChatDialog"

    required property SessionBridge bridge

    property string errorText: ""

    title: qsTr("New Chat")
    modal: true
    focus: true
    anchors.centerIn: Overlay.overlay
    padding: 12
    standardButtons: Dialog.Cancel
    width: Math.min(540, Math.max(320, (parent ? parent.width : 588) - 48))
    height: Math.min(460, Math.max(280, (parent ? parent.height : 600) - 48))

    function openNewChat(): void {
        root.errorText = ""
        newChatInput.text = ""
        root.bridge.newChat.query = ""
        newChatListView.currentIndex = newChatListView.count > 0 ? 0 : -1
        newChatListView.positionViewAtBeginning()
        root.open()
        newChatInput.forceActiveFocus()
    }

    function moveSelection(delta: int): void {
        if (newChatListView.count <= 0) {
            newChatListView.currentIndex = -1
            return
        }
        const base = newChatListView.currentIndex < 0 ? 0 : newChatListView.currentIndex
        const next = Math.max(0, Math.min(newChatListView.count - 1, base + delta))
        newChatListView.currentIndex = next
        newChatListView.positionViewAtIndex(next, ListView.Contain)
    }

    function acceptRow(row: int): void {
        if (row < 0 || row >= newChatListView.count) {
            return
        }
        newChatListView.currentIndex = row
        if (root.bridge.openNewChatRow(row)) {
            root.errorText = ""
            root.accept()
        } else {
            root.errorText = qsTr("Enter a phone number or email address")
        }
    }

    function confirmSelection(): void {
        if (newChatListView.count > 0 && newChatListView.currentIndex >= 0) {
            root.acceptRow(newChatListView.currentIndex)
            return
        }
        if (newChatInput.text.trim().length > 0) {
            root.errorText = qsTr("Enter a phone number or email address")
        }
    }

    function handleNavigationKey(event: KeyEvent): void {
        if (event.key === Qt.Key_Up
                || (event.key === Qt.Key_P && (event.modifiers & Qt.ControlModifier))) {
            event.accepted = true
            root.moveSelection(-1)
        } else if (event.key === Qt.Key_Down
                   || (event.key === Qt.Key_N && (event.modifiers & Qt.ControlModifier))) {
            event.accepted = true
            root.moveSelection(1)
        } else if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter) {
            event.accepted = true
            root.confirmSelection()
        }
    }

    onAboutToShow: root.errorText = ""
    onOpened: newChatInput.forceActiveFocus()

    Connections {
        target: root.bridge.newChat

        function onModelReset(): void {
            if (newChatListView.count <= 0) {
                newChatListView.currentIndex = -1
            } else if (newChatListView.currentIndex < 0
                       || newChatListView.currentIndex >= newChatListView.count) {
                newChatListView.currentIndex = 0
            }
        }
    }

    contentItem: ColumnLayout {
        spacing: 10

        TextField {
            id: newChatInput
            objectName: "newChatInput"
            Layout.fillWidth: true
            Layout.minimumHeight: clearNewChatButton.height
            placeholderText: qsTr("Name, phone number, or email…")
            selectByMouse: true
            rightPadding: clearNewChatButton.visible ? clearNewChatButton.width + 10 : 8

            onTextChanged: {
                root.errorText = ""
                root.bridge.newChat.query = text
                newChatListView.currentIndex = newChatListView.count > 0 ? 0 : -1
            }

            Keys.onPressed: (event) => root.handleNavigationKey(event)

            Button {
                id: clearNewChatButton
                objectName: "clearNewChatButton"
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                anchors.rightMargin: 4
                width: Math.max(22, implicitHeight)
                height: Math.max(22, implicitHeight)
                padding: 0
                flat: true
                text: "×"
                visible: newChatInput.text.length > 0
                Accessible.name: qsTr("Clear recipient input")
                onClicked: {
                    newChatInput.text = ""
                    newChatInput.forceActiveFocus()
                }
            }
        }

        Label {
            id: newChatErrorLabel
            objectName: "newChatErrorLabel"
            visible: root.errorText !== ""
            text: root.errorText
            color: "#c44536"
            wrapMode: Text.Wrap
            Layout.fillWidth: true
            Layout.minimumWidth: 0
            font.pointSize: Math.max(8, newChatInput.font.pointSize * 0.88)
        }

        Rectangle {
            Layout.fillWidth: true
            Layout.fillHeight: true
            radius: 6
            color: root.palette.base
            border.width: 1
            border.color: Qt.alpha(root.palette.text, 0.14)

            ListView {
                id: newChatListView
                objectName: "newChatListView"
                anchors.fill: parent
                anchors.margins: 1
                clip: true
                model: root.bridge.newChat
                boundsBehavior: Flickable.StopAtBounds
                highlightFollowsCurrentItem: false

                ScrollBar.vertical: ScrollBar {
                    policy: ScrollBar.AsNeeded
                }

                onCountChanged: {
                    if (count === 0) {
                        currentIndex = -1
                    } else if (currentIndex < 0 || currentIndex >= count) {
                        currentIndex = 0
                    }
                }

                Keys.onPressed: (event) => root.handleNavigationKey(event)

                Label {
                    anchors.centerIn: parent
                    width: parent.width - 32
                    horizontalAlignment: Text.AlignHCenter
                    wrapMode: Text.Wrap
                    visible: newChatListView.count === 0
                    color: Qt.alpha(root.palette.text, 0.6)
                    text: newChatInput.text.trim().length > 0
                          ? qsTr("No matching contacts or valid address")
                          : qsTr("Enter a phone number or email address to start a chat")
                }

                delegate: ItemDelegate {
                    id: newChatDelegate
                    objectName: "newChatRow_" + index

                    required property int index
                    required property bool isDirect
                    required property double chatId
                    required property string title
                    required property string subtitle
                    required property string directTo

                    readonly property bool isSelected: ListView.isCurrentItem

                    width: newChatListView.width
                    implicitHeight: newChatColumn.implicitHeight + 12
                    leftPadding: 12
                    rightPadding: 12
                    topPadding: 6
                    bottomPadding: 6
                    highlighted: isSelected
                    onClicked: root.acceptRow(newChatDelegate.index)

                    background: Item {
                        Rectangle {
                            anchors.fill: parent
                            anchors.leftMargin: 4
                            anchors.rightMargin: 4
                            anchors.topMargin: 2
                            anchors.bottomMargin: 2
                            radius: 6
                            color: newChatDelegate.isSelected
                                   ? root.palette.highlight
                                   : (newChatDelegate.hovered
                                      ? Qt.alpha(root.palette.highlight, 0.14)
                                      : "transparent")
                            border.width: !newChatDelegate.isSelected && newChatDelegate.hovered
                                          ? 1
                                          : 0
                            border.color: Qt.alpha(root.palette.highlight, 0.28)
                        }
                    }

                    contentItem: ColumnLayout {
                        id: newChatColumn
                        spacing: 2

                        RowLayout {
                            Layout.fillWidth: true
                            spacing: 8

                            Label {
                                id: newChatTitleLabel
                                Layout.fillWidth: true
                                Layout.minimumWidth: 0
                                text: newChatDelegate.title
                                font.bold: newChatDelegate.isDirect
                                elide: Text.ElideRight
                                color: newChatDelegate.isSelected
                                       ? root.palette.highlightedText
                                       : root.palette.text
                            }

                            Rectangle {
                                visible: newChatDelegate.isDirect
                                radius: 4
                                color: newChatDelegate.isSelected
                                       ? Qt.alpha(root.palette.highlightedText, 0.2)
                                       : Qt.alpha(root.palette.highlight, 0.16)
                                implicitWidth: newTagLabel.implicitWidth + 10
                                implicitHeight: newTagLabel.implicitHeight + 4
                                Layout.alignment: Qt.AlignVCenter

                                Label {
                                    id: newTagLabel
                                    anchors.centerIn: parent
                                    text: qsTr("New")
                                    font.pointSize: Math.max(8, newChatTitleLabel.font.pointSize * 0.82)
                                    color: newChatDelegate.isSelected
                                           ? root.palette.highlightedText
                                           : root.palette.text
                                }
                            }
                        }

                        Label {
                            visible: newChatDelegate.subtitle !== ""
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                            text: newChatDelegate.subtitle
                            elide: Text.ElideRight
                            font.pointSize: Math.max(8, newChatTitleLabel.font.pointSize * 0.88)
                            color: newChatDelegate.isSelected
                                   ? root.palette.highlightedText
                                   : Qt.alpha(root.palette.text, 0.72)
                        }
                    }
                }
            }
        }
    }
}
