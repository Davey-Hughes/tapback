pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Dialogs
import QtQuick.Layouts
import Tapback 1.0

Rectangle {
    id: root

    required property SessionBridge bridge

    readonly property bool composeEnabled: root.bridge.canSend && !root.bridge.readOnly
    readonly property bool canSubmitDraft: root.composeEnabled
                                         && (draftInput.text.trim().length > 0
                                             || root.bridge.hasStagedAttachment)

    color: root.palette.window
    implicitHeight: Math.max(52, composeColumn.implicitHeight + 16)

    function openAttachDialog(): void {
        if (root.composeEnabled) {
            attachFileDialog.open()
        }
    }

    FileDialog {
        id: attachFileDialog
        objectName: "attachFileDialog"
        title: qsTr("Attach File")
        fileMode: FileDialog.OpenFile
        onAccepted: root.bridge.stageAttachmentUrl(selectedFile)
    }

    Rectangle {
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: parent.top
        height: 1
        color: Qt.alpha(root.palette.text, 0.14)
    }

    ColumnLayout {
        id: composeColumn
        anchors.fill: parent
        anchors.margins: 8
        spacing: 6

        Rectangle {
            id: stagedAttachmentChip
            objectName: "stagedAttachmentChip"
            visible: root.bridge.hasStagedAttachment
            Layout.fillWidth: true
            implicitHeight: chipRow.implicitHeight + 10
            radius: 8
            color: root.palette.alternateBase
            border.width: 1
            border.color: Qt.alpha(root.palette.text, 0.14)

            RowLayout {
                id: chipRow
                anchors.fill: parent
                anchors.leftMargin: 8
                anchors.rightMargin: 6
                anchors.topMargin: 5
                anchors.bottomMargin: 5
                spacing: 8

                Rectangle {
                    visible: root.bridge.stagedAttachmentKind === "photo"
                    Layout.preferredWidth: 36
                    Layout.preferredHeight: 36
                    radius: 4
                    clip: true
                    color: Qt.alpha(root.palette.text, 0.08)

                    Image {
                        anchors.fill: parent
                        source: parent.visible ? root.bridge.stagedAttachmentPreviewUrl : ""
                        asynchronous: true
                        cache: false
                        fillMode: Image.PreserveAspectCrop
                        sourceSize.width: 72
                        sourceSize.height: 72
                    }
                }

                Label {
                    id: stagedAttachmentLabel
                    objectName: "stagedAttachmentLabel"
                    text: root.bridge.stagedAttachmentSizeText !== ""
                          ? root.bridge.stagedAttachmentName + " · "
                            + root.bridge.stagedAttachmentSizeText
                          : root.bridge.stagedAttachmentName
                    elide: Text.ElideMiddle
                    color: root.palette.windowText
                    Layout.fillWidth: true
                    Layout.minimumWidth: 0
                }

                Button {
                    id: clearStagedAttachmentButton
                    objectName: "clearStagedAttachmentButton"
                    text: "×"
                    flat: true
                    implicitWidth: 26
                    implicitHeight: 26
                    padding: 0
                    Accessible.name: qsTr("Remove staged attachment")
                    onClicked: root.bridge.clearStagedAttachment()
                }
            }
        }

        RowLayout {
            id: composeRow
            Layout.fillWidth: true
            spacing: 8

            Button {
                id: attachButton
                objectName: "attachButton"
                text: qsTr("Attach")
                flat: true
                enabled: root.composeEnabled
                Layout.alignment: Qt.AlignBottom
                onClicked: root.openAttachDialog()
            }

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
                        if (root.bridge.hasStagedAttachment) {
                            return qsTr("Add a caption…")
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
                        if (event.matches(StandardKey.Paste)) {
                            if (root.composeEnabled && root.bridge.pasteClipboardImage()) {
                                event.accepted = true
                            }
                            return
                        }
                        if ((event.key === Qt.Key_Return || event.key === Qt.Key_Enter)
                                && !(event.modifiers & Qt.ShiftModifier)) {
                            event.accepted = true
                            if (root.canSubmitDraft) {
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
                enabled: root.canSubmitDraft
                Layout.alignment: Qt.AlignBottom
                onClicked: root.bridge.sendCurrentDraft()
            }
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
