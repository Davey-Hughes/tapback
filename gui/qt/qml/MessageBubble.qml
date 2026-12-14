pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

Item {
    id: root
    objectName: "messageBubble_" + (isLocal ? "local_" : "row_") + Math.trunc(messageId)

    required property SessionBridge bridge
    required property real listWidth
    required property int index
    required property bool isLocal
    required property double messageId
    required property bool fromMe
    required property string sender
    required property bool showSender
    required property bool showDayHeader
    required property string dayHeaderText
    required property string bodyText
    required property bool isUnsent
    required property bool isUnsupported
    required property bool edited
    required property bool hasReply
    required property string replyText
    required property string timeText
    required property var reactions
    required property var attachments
    required property bool hasSendState
    required property string sendStateText
    required property bool canRetry
    required property bool sendFailed
    required property string deliveryText
    required property bool deliveryFailed
    required property bool isSearchMatch
    required property bool isCurrentSearchMatch

    readonly property real maxBubbleWidth: Math.max(180, (root.listWidth - 32) * 0.72)
    readonly property real maxContentWidth: Math.max(156, maxBubbleWidth - 24)
    readonly property string bodyDisplayText: {
        if (root.isUnsent || root.isUnsupported) {
            return root.bodyText
        }
        if (root.edited && root.bodyText !== "") {
            return root.bodyText + " (edited)"
        }
        return root.bodyText
    }
    readonly property color bubbleBackgroundColor: {
        if (root.fromMe) {
            return root.sendFailed
                   ? Qt.alpha("#c44536", 0.16)
                   : root.palette.highlight
        }
        return root.palette.alternateBase
    }
    readonly property color bubbleBorderColor: {
        if (root.isCurrentSearchMatch) {
            return root.fromMe && !root.sendFailed
                   ? root.palette.highlightedText
                   : root.palette.highlight
        }
        if (root.isSearchMatch) {
            return root.fromMe && !root.sendFailed
                   ? Qt.alpha(root.palette.highlightedText, 0.75)
                   : Qt.alpha(root.palette.highlight, 0.72)
        }
        if (root.fromMe && root.sendFailed) {
            return "#c44536"
        }
        if (!root.fromMe) {
            return Qt.alpha(root.palette.text, 0.16)
        }
        return "transparent"
    }
    readonly property color bubbleTextColor: {
        if (root.fromMe && !root.sendFailed) {
            return root.palette.highlightedText
        }
        return root.palette.text
    }

    width: root.listWidth
    implicitHeight: outerColumn.implicitHeight + outerColumn.anchors.topMargin + 4

    Rectangle {
        id: searchRowBackdrop
        anchors.fill: parent
        anchors.leftMargin: 6
        anchors.rightMargin: 6
        anchors.topMargin: 1
        anchors.bottomMargin: 1
        radius: 10
        visible: root.isCurrentSearchMatch
        color: Qt.alpha(root.palette.highlight, 0.14)
    }

    ColumnLayout {
        id: outerColumn
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: parent.top
        anchors.leftMargin: 16
        anchors.rightMargin: 16
        anchors.topMargin: root.showDayHeader ? 8 : 2
        spacing: 4

        RowLayout {
            visible: root.showDayHeader
            Layout.fillWidth: true
            Layout.topMargin: 4
            Layout.bottomMargin: 4
            spacing: 10

            Rectangle {
                Layout.fillWidth: true
                implicitHeight: 1
                color: Qt.alpha(root.palette.text, 0.14)
            }

            Label {
                id: dayHeaderLabel
                objectName: "dayHeaderLabel"
                text: root.dayHeaderText
                color: Qt.alpha(root.palette.text, 0.7)
                font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.88)
            }

            Rectangle {
                Layout.fillWidth: true
                implicitHeight: 1
                color: Qt.alpha(root.palette.text, 0.14)
            }
        }

        Label {
            id: senderLabel
            objectName: "senderLabel"
            visible: root.showSender
            text: root.sender
            font.bold: true
            font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.9)
            color: Qt.alpha(root.palette.text, 0.78)
            Layout.leftMargin: 4
            Layout.topMargin: 4
            Layout.alignment: Qt.AlignLeft
        }

        Rectangle {
            id: bubbleRect
            objectName: "bubbleRect"
            Layout.alignment: root.fromMe ? Qt.AlignRight : Qt.AlignLeft
            implicitWidth: Math.min(root.maxBubbleWidth, Math.max(36, bubbleColumn.implicitWidth + 24))
            implicitHeight: bubbleColumn.implicitHeight + 16
            radius: 14
            color: root.bubbleBackgroundColor
            border.color: root.bubbleBorderColor
            border.width: root.isCurrentSearchMatch
                          ? 2.5
                          : (root.isSearchMatch
                             ? 1.5
                             : (root.fromMe && !root.sendFailed ? 0 : 1))

            // Keep search highlights visible on outgoing bubbles whose fill is already highlight.
            Rectangle {
                visible: root.fromMe && !root.sendFailed
                         && (root.isSearchMatch || root.isCurrentSearchMatch)
                anchors.fill: parent
                anchors.margins: -3
                radius: 17
                color: "transparent"
                border.width: root.isCurrentSearchMatch ? 2 : 1.5
                border.color: root.isCurrentSearchMatch
                              ? root.palette.highlight
                              : Qt.alpha(root.palette.highlight, 0.72)
            }

            ColumnLayout {
                id: bubbleColumn
                anchors.left: parent.left
                anchors.top: parent.top
                anchors.leftMargin: 12
                anchors.topMargin: 8
                spacing: 6

                Rectangle {
                    id: replyStrip
                    objectName: "replyStrip"
                    visible: root.hasReply
                    Layout.maximumWidth: root.maxContentWidth
                    implicitWidth: Math.min(root.maxContentWidth, replyRow.implicitWidth + 14)
                    implicitHeight: replyRow.implicitHeight + 8
                    radius: 6
                    color: root.fromMe && !root.sendFailed
                           ? Qt.alpha(root.palette.highlightedText, 0.15)
                           : Qt.alpha(root.palette.text, 0.07)

                    RowLayout {
                        id: replyRow
                        anchors.fill: parent
                        anchors.margins: 4
                        spacing: 6

                        Rectangle {
                            implicitWidth: 3
                            Layout.fillHeight: true
                            radius: 1.5
                            color: root.fromMe && !root.sendFailed
                                   ? Qt.alpha(root.palette.highlightedText, 0.75)
                                   : root.palette.highlight
                        }

                        Label {
                            id: replyQuoteLabel
                            objectName: "replyQuoteLabel"
                            text: root.replyText
                            elide: Text.ElideRight
                            font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.88)
                            color: root.bubbleTextColor
                            opacity: 0.88
                            Layout.maximumWidth: root.maxContentWidth - 20
                        }
                    }
                }

                Repeater {
                    id: attachmentRepeater
                    model: root.attachments

                    delegate: Item {
                        id: attDelegate

                        required property var modelData
                        readonly property int attIndex: Number(modelData.index ?? 0)
                        readonly property string attKind: String(modelData.kind ?? "file")
                        readonly property string attName: String(modelData.name ?? "attachment")
                        readonly property string attSizeText: String(modelData.sizeText ?? "")
                        readonly property string previewState: String(modelData.previewState ?? "none")
                        readonly property url previewUrl: modelData.previewUrl ?? ""
                        readonly property string previewError: String(modelData.previewError ?? "")
                        readonly property string chipLabel: attSizeText !== ""
                                                            ? attName + " · " + attSizeText
                                                            : attName

                        Layout.maximumWidth: root.maxContentWidth
                        implicitWidth: attLoader.implicitWidth
                        implicitHeight: attLoader.implicitHeight

                        ColumnLayout {
                            id: attLoader
                            spacing: 4

                            Rectangle {
                                id: photoNoneChip
                                objectName: "attachmentPhotoNoneChip"
                                visible: attDelegate.attKind === "photo"
                                         && attDelegate.previewState === "none"
                                radius: 8
                                color: root.fromMe && !root.sendFailed
                                       ? Qt.alpha(root.palette.highlightedText, 0.16)
                                       : Qt.alpha(root.palette.text, 0.08)
                                implicitWidth: Math.min(root.maxContentWidth, photoNoneLabel.implicitWidth + 16)
                                implicitHeight: photoNoneLabel.implicitHeight + 12

                                Label {
                                    id: photoNoneLabel
                                    anchors.centerIn: parent
                                    width: Math.min(implicitWidth, root.maxContentWidth - 16)
                                    elide: Text.ElideRight
                                    text: attDelegate.chipLabel + " · click to load"
                                    color: root.bubbleTextColor
                                }

                                MouseArea {
                                    anchors.fill: parent
                                    cursorShape: Qt.PointingHandCursor
                                    onClicked: root.bridge.loadPreview(root.messageId, attDelegate.attIndex)
                                }
                            }

                            RowLayout {
                                id: photoLoadingRow
                                objectName: "attachmentPhotoLoading"
                                visible: attDelegate.attKind === "photo"
                                         && attDelegate.previewState === "loading"
                                spacing: 6

                                BusyIndicator {
                                    running: parent.visible
                                    implicitWidth: 18
                                    implicitHeight: 18
                                }

                                Label {
                                    text: qsTr("Loading %1…").arg(attDelegate.attName)
                                    color: root.bubbleTextColor
                                    elide: Text.ElideRight
                                    Layout.maximumWidth: root.maxContentWidth - 28
                                }
                            }

                            Rectangle {
                                id: photoReadyBox
                                visible: attDelegate.attKind === "photo"
                                         && attDelegate.previewState === "ready"
                                radius: 8
                                color: root.fromMe && !root.sendFailed
                                       ? Qt.alpha(root.palette.highlightedText, 0.12)
                                       : Qt.alpha(root.palette.text, 0.05)
                                border.width: 1
                                border.color: root.fromMe && !root.sendFailed
                                              ? Qt.alpha(root.palette.highlightedText, 0.25)
                                              : Qt.alpha(root.palette.text, 0.14)
                                implicitWidth: previewImage.width + 4
                                implicitHeight: previewImage.height + 4

                                Image {
                                    id: previewImage
                                    objectName: "attachmentPreviewImage"
                                    anchors.centerIn: parent
                                    source: photoReadyBox.visible ? attDelegate.previewUrl : ""
                                    asynchronous: true
                                    cache: false
                                    fillMode: Image.PreserveAspectFit
                                    width: Math.min(root.maxContentWidth - 4,
                                                    Math.max(120, implicitWidth))
                                    height: implicitWidth > 0
                                            ? Math.min(240, Math.max(80, width * (implicitHeight / implicitWidth)))
                                            : 120

                                    MouseArea {
                                        objectName: "attachmentPreviewMouseArea"
                                        anchors.fill: parent
                                        cursorShape: Qt.PointingHandCursor
                                        onClicked: root.bridge.openAttachment(root.messageId,
                                                                              attDelegate.attIndex)
                                    }
                                }
                            }

                            Rectangle {
                                id: fallbackChip
                                objectName: "attachmentOpenChip"
                                visible: (attDelegate.attKind === "photo"
                                          && attDelegate.previewState === "failed")
                                         || attDelegate.attKind === "file"
                                radius: 8
                                color: root.fromMe && !root.sendFailed
                                       ? Qt.alpha(root.palette.highlightedText, 0.16)
                                       : Qt.alpha(root.palette.text, 0.08)
                                implicitWidth: Math.min(root.maxContentWidth, fallbackLabel.implicitWidth + 16)
                                implicitHeight: fallbackLabel.implicitHeight + 12

                                Label {
                                    id: fallbackLabel
                                    anchors.centerIn: parent
                                    width: Math.min(implicitWidth, root.maxContentWidth - 16)
                                    elide: Text.ElideRight
                                    text: attDelegate.attKind === "photo" && attDelegate.previewError !== ""
                                          ? attDelegate.chipLabel + " (preview failed)"
                                          : attDelegate.chipLabel
                                    color: root.bubbleTextColor
                                }

                                MouseArea {
                                    anchors.fill: parent
                                    cursorShape: Qt.PointingHandCursor
                                    onClicked: root.bridge.openAttachment(root.messageId,
                                                                          attDelegate.attIndex)
                                }
                            }

                            Rectangle {
                                id: missingChip
                                objectName: "attachmentMissingChip"
                                visible: attDelegate.attKind === "missing"
                                radius: 8
                                opacity: 0.65
                                color: root.fromMe && !root.sendFailed
                                       ? Qt.alpha(root.palette.highlightedText, 0.12)
                                       : Qt.alpha(root.palette.text, 0.06)
                                implicitWidth: Math.min(root.maxContentWidth, missingLabel.implicitWidth + 16)
                                implicitHeight: missingLabel.implicitHeight + 12

                                Label {
                                    id: missingLabel
                                    anchors.centerIn: parent
                                    width: Math.min(implicitWidth, root.maxContentWidth - 16)
                                    elide: Text.ElideRight
                                    text: attDelegate.attName + " (missing)"
                                    font.italic: true
                                    color: root.bubbleTextColor
                                }
                            }
                        }
                    }
                }

                TextEdit {
                    id: bodyTextEdit
                    objectName: "bodyTextEdit"
                    visible: root.bodyDisplayText !== ""
                    readOnly: true
                    selectByMouse: true
                    wrapMode: TextEdit.Wrap
                    text: root.bodyDisplayText
                    color: root.bubbleTextColor
                    selectedTextColor: root.palette.highlightedText
                    selectionColor: root.fromMe && !root.sendFailed
                                    ? Qt.alpha(root.palette.highlightedText, 0.35)
                                    : root.palette.highlight
                    font.italic: root.isUnsent || root.isUnsupported
                    Layout.preferredWidth: Math.min(implicitWidth, root.maxContentWidth)
                }
            }
        }

        Flow {
            id: reactionsFlow
            objectName: "reactionsFlow"
            visible: root.reactions.length > 0
            spacing: 4
            Layout.alignment: root.fromMe ? Qt.AlignRight : Qt.AlignLeft
            Layout.maximumWidth: root.maxBubbleWidth

            Repeater {
                model: root.reactions

                delegate: Rectangle {
                    id: reactionPill
                    objectName: "reactionPill"

                    required property var modelData
                    readonly property string labelText: String(modelData.label ?? "")
                    readonly property bool isMine: Boolean(modelData.mine)

                    radius: 10
                    color: isMine
                           ? Qt.alpha(root.palette.highlight, 0.18)
                           : root.palette.alternateBase
                    border.width: 1
                    border.color: isMine
                                  ? root.palette.highlight
                                  : Qt.alpha(root.palette.text, 0.16)
                    implicitWidth: reactionLabel.implicitWidth + 12
                    implicitHeight: reactionLabel.implicitHeight + 4

                    Label {
                        id: reactionLabel
                        objectName: "reactionLabel"
                        anchors.centerIn: parent
                        text: reactionPill.labelText
                        color: root.palette.text
                        font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.88)
                    }
                }
            }
        }

        RowLayout {
            id: footerRow
            spacing: 8
            Layout.alignment: root.fromMe ? Qt.AlignRight : Qt.AlignLeft

            Label {
                id: timeLabel
                objectName: "timeLabel"
                text: root.timeText
                font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.85)
                color: Qt.alpha(root.palette.text, 0.65)
            }

            Label {
                id: sendStateLabel
                objectName: "sendStateLabel"
                visible: root.hasSendState && root.sendStateText !== ""
                text: root.sendStateText
                font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.85)
                color: root.sendFailed ? "#c44536" : Qt.alpha(root.palette.text, 0.72)
            }

            Label {
                id: deliveryLabel
                objectName: "deliveryLabel"
                visible: root.deliveryText !== ""
                text: root.deliveryText
                font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.85)
                color: root.deliveryFailed ? "#c44536" : Qt.alpha(root.palette.text, 0.72)
            }

            Button {
                id: retryButton
                objectName: "retryButton"
                visible: root.canRetry
                text: qsTr("Edit / Retry")
                flat: true
                onClicked: root.bridge.retryFailedMessage(root.messageId)
            }
        }
    }
}
