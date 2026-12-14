pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

Rectangle {
    id: root

    required property SessionBridge bridge

    readonly property bool composeEnabled: root.bridge.canSend && !root.bridge.readOnly

    color: root.palette.window
    implicitHeight: Math.max(52, composeRow.implicitHeight + 16)

    Rectangle {
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: parent.top
        height: 1
        color: Qt.alpha(root.palette.text, 0.14)
    }

    RowLayout {
        id: composeRow
        anchors.fill: parent
        anchors.margins: 8
        spacing: 8

        ScrollView {
            id: composeScroll
            objectName: "composeScrollView"
            Layout.fillWidth: true
            Layout.maximumHeight: 140
            implicitHeight: Math.min(140, Math.max(36, draftInput.implicitHeight))
            contentWidth: availableWidth
            ScrollBar.horizontal.policy: ScrollBar.AlwaysOff

            TextArea {
                id: draftInput
                objectName: "composeTextArea"
                enabled: root.composeEnabled
                wrapMode: TextArea.Wrap
                selectByMouse: true
                placeholderText: {
                    if (root.bridge.readOnly) {
                        return qsTr("Read-only mode (--read-only)")
                    }
                    if (!root.bridge.hasActiveChat && !root.bridge.isDirect) {
                        return qsTr("Select a chat")
                    }
                    if (!root.bridge.linkConnected) {
                        return qsTr("Disconnected — cannot send")
                    }
                    if (!root.bridge.canSend) {
                        return qsTr("Cannot send to this chat")
                    }
                    return qsTr("Message")
                }

                Component.onCompleted: {
                    if (text !== root.bridge.draftText) {
                        text = root.bridge.draftText
                    }
                }

                onTextChanged: {
                    if (text !== root.bridge.draftText) {
                        root.bridge.draftText = text
                    }
                }

                Keys.onPressed: (event) => {
                    if ((event.key === Qt.Key_Return || event.key === Qt.Key_Enter)
                            && !(event.modifiers & Qt.ShiftModifier)) {
                        event.accepted = true
                        if (root.composeEnabled && draftInput.text.trim().length > 0) {
                            root.bridge.sendCurrentDraft()
                        }
                    }
                }
            }
        }

        Button {
            id: sendButton
            objectName: "sendButton"
            text: qsTr("Send")
            enabled: root.composeEnabled && draftInput.text.trim().length > 0
            Layout.alignment: Qt.AlignBottom
            onClicked: root.bridge.sendCurrentDraft()
        }
    }

    Connections {
        target: root.bridge

        function onDraftTextChanged(): void {
            if (draftInput.text !== root.bridge.draftText) {
                draftInput.text = root.bridge.draftText
                draftInput.cursorPosition = draftInput.length
            }
        }

        function onFocusComposeRequested(): void {
            draftInput.forceActiveFocus()
            draftInput.cursorPosition = draftInput.length
        }
    }
}
