pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Dialogs
import QtQuick.Layouts
import Tapback 1.0

Rectangle {
    id: root

    required property SessionBridge bridge
    required property color accentColor
    required property color accentTextColor

    readonly property bool composeEnabled: root.bridge.canSend
                                         && !root.bridge.readOnly
                                         && !root.bridge.threadOpen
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

    function focusInput(): void {
        if (root.composeEnabled) {
            draftInput.forceActiveFocus()
            draftInput.cursorPosition = draftInput.length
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
                    hoverEnabled: true
                    implicitWidth: 24
                    implicitHeight: 24
                    padding: 0
                    Accessible.name: qsTr("Remove staged attachment")
                    onClicked: root.bridge.clearStagedAttachment()

                    background: Rectangle {
                        radius: 12
                        color: clearStagedAttachmentButton.hovered
                               ? Qt.alpha(root.palette.text, 0.1)
                               : "transparent"
                    }

                    contentItem: Label {
                        text: clearStagedAttachmentButton.text
                        color: Qt.alpha(root.palette.windowText,
                                        clearStagedAttachmentButton.hovered ? 0.95 : 0.65)
                        horizontalAlignment: Text.AlignHCenter
                        verticalAlignment: Text.AlignVCenter
                    }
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
                enabled: root.composeEnabled
                hoverEnabled: true
                padding: 0
                implicitWidth: 30
                implicitHeight: 30
                Layout.preferredWidth: 30
                Layout.preferredHeight: 30
                Layout.alignment: Qt.AlignBottom
                Layout.bottomMargin: 3
                Accessible.name: qsTr("Attach file")
                ToolTip.visible: hovered
                ToolTip.text: qsTr("Attach file (Ctrl+O)")
                onClicked: root.openAttachDialog()

                background: Rectangle {
                    radius: 15
                    color: attachButton.enabled && attachButton.hovered
                           ? Qt.alpha(root.palette.text, 0.14)
                           : Qt.alpha(root.palette.text, 0.08)
                }

                contentItem: Label {
                    text: "+"
                    font.pixelSize: 18
                    font.weight: Font.Medium
                    color: attachButton.enabled
                           ? root.palette.windowText
                           : Qt.alpha(root.palette.windowText, 0.35)
                    horizontalAlignment: Text.AlignHCenter
                    verticalAlignment: Text.AlignVCenter
                }
            }

            Rectangle {
                id: composePill
                objectName: "composePill"
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                implicitHeight: Math.max(36, Math.min(140, pillRow.implicitHeight + 6))
                radius: 18
                color: root.palette.base
                border.width: draftInput.activeFocus ? 1.5 : 1
                border.color: draftInput.activeFocus
                              ? root.accentColor
                              : Qt.alpha(root.palette.text, 0.18)

                RowLayout {
                    id: pillRow
                    anchors.fill: parent
                    anchors.leftMargin: 12
                    anchors.rightMargin: 5
                    anchors.topMargin: 3
                    anchors.bottomMargin: 3
                    spacing: 6

                    ScrollView {
                        id: composeScroll
                        objectName: "composeScrollView"
                        Layout.fillWidth: true
                        Layout.minimumWidth: 0
                        Layout.maximumHeight: 134
                        Layout.alignment: Qt.AlignVCenter
                        implicitHeight: Math.min(134, Math.max(30, draftInput.implicitHeight))
                        contentWidth: availableWidth
                        ScrollBar.horizontal.policy: ScrollBar.AlwaysOff

                        TextArea {
                            id: draftInput
                            objectName: "composeTextArea"
                            enabled: root.composeEnabled
                            wrapMode: TextArea.Wrap
                            selectByMouse: true
                            topPadding: 5
                            bottomPadding: 5
                            leftPadding: 2
                            rightPadding: 2
                            color: root.palette.text
                            placeholderTextColor: Qt.alpha(root.palette.text, 0.5)
                            selectionColor: root.accentColor
                            selectedTextColor: root.accentTextColor
                            background: Item {}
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
                        enabled: root.canSubmitDraft
                        hoverEnabled: true
                        padding: 0
                        implicitWidth: 26
                        implicitHeight: 26
                        Layout.preferredWidth: 26
                        Layout.preferredHeight: 26
                        Layout.alignment: Qt.AlignBottom
                        Layout.bottomMargin: 2
                        Accessible.name: qsTr("Send message")
                        ToolTip.visible: hovered && sendButton.enabled
                        ToolTip.text: qsTr("Send")
                        onClicked: root.bridge.sendCurrentDraft()

                        background: Rectangle {
                            radius: 13
                            color: sendButton.enabled
                                   ? (sendButton.pressed
                                      ? Qt.darker(root.accentColor, 1.12)
                                      : root.accentColor)
                                   : Qt.alpha(root.palette.text, 0.14)
                        }

                        contentItem: Label {
                            text: "↑"
                            font.bold: true
                            color: sendButton.enabled
                                   ? root.accentTextColor
                                   : Qt.alpha(root.palette.text, 0.4)
                            horizontalAlignment: Text.AlignHCenter
                            verticalAlignment: Text.AlignVCenter
                        }
                    }
                }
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
            if (!root.bridge.threadOpen) {
                draftInput.forceActiveFocus()
                draftInput.cursorPosition = draftInput.length
            }
        }
    }
}
