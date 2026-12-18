pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

Item {
    id: root
    objectName: "threadOverlay"

    required property SessionBridge bridge
    required property color accentColor
    required property color accentTextColor
    required property bool darkTheme
    property bool modalDialogOpen: false
    property bool searchCapturingEsc: false

    focus: true
    visible: root.bridge.threadOpen
    z: 8

    onVisibleChanged: {
        if (visible) {
            root.forceActiveFocus()
            threadListView.stickToBottom = true
            threadListView.programmaticScroll = true
            threadListView.syncScrollMetrics()
            Qt.callLater(threadListView.scrollToBottom)
        } else {
            threadListView.programmaticScroll = false
        }
    }

    Shortcut {
        sequences: [StandardKey.Cancel]
        enabled: root.visible && !root.modalDialogOpen && !root.searchCapturingEsc
        onActivated: root.bridge.closeThread()
    }

    Connections {
        target: root.bridge.threadMessages

        function onModelAboutToBeReset(): void {
            threadListView.programmaticScroll = true
        }

        function onModelReset(): void {
            threadListView.syncScrollMetrics()
            if (root.visible && threadListView.stickToBottom && threadListView.count > 0) {
                Qt.callLater(threadListView.scrollToBottom)
            } else {
                threadListView.programmaticScroll = false
            }
        }
    }

    Rectangle {
        id: backdrop
        objectName: "threadOverlayBackdrop"
        anchors.fill: parent
        color: root.darkTheme ? Qt.rgba(0, 0, 0, 0.56) : Qt.rgba(0, 0, 0, 0.32)

        MouseArea {
            anchors.fill: parent
            acceptedButtons: Qt.AllButtons
            hoverEnabled: true
            onClicked: root.bridge.closeThread()
            onWheel: (wheel) => {
                wheel.accepted = true
            }
        }
    }

    Rectangle {
        id: card
        objectName: "threadOverlayCard"
        anchors.centerIn: parent
        width: Math.min(560, Math.max(260, root.width - 48))
        height: Math.min(640, Math.max(220, root.height - 48))
        radius: 12
        clip: true
        color: root.palette.window
        border.width: 1
        border.color: Qt.alpha(root.palette.text, root.darkTheme ? 0.18 : 0.14)

        // Absorb pointer events inside the card so clicks never fall through to the backdrop.
        MouseArea {
            anchors.fill: parent
            acceptedButtons: Qt.AllButtons
            hoverEnabled: true
            onWheel: (wheel) => {
                wheel.accepted = true
            }
        }

        ColumnLayout {
            anchors.fill: parent
            spacing: 0

            Rectangle {
                id: headerBar
                Layout.fillWidth: true
                implicitHeight: Math.max(44, headerRow.implicitHeight + 16)
                color: root.palette.window

                RowLayout {
                    id: headerRow
                    anchors.fill: parent
                    anchors.leftMargin: 16
                    anchors.rightMargin: 10
                    spacing: 8

                    Label {
                        id: headerTitleLabel
                        objectName: "threadOverlayTitle"
                        Layout.fillWidth: true
                        Layout.minimumWidth: 0
                        text: "Thread · " + root.bridge.threadTitle
                        font.bold: true
                        elide: Text.ElideRight
                        color: root.palette.windowText
                    }

                    ToolButton {
                        id: closeButton
                        objectName: "threadOverlayCloseButton"
                        hoverEnabled: true
                        padding: 0
                        implicitWidth: 28
                        implicitHeight: 28
                        text: "×"
                        Accessible.name: qsTr("Close thread")
                        onClicked: root.bridge.closeThread()

                        background: Rectangle {
                            radius: 6
                            color: closeButton.hovered
                                   ? Qt.alpha(root.palette.text, 0.08)
                                   : "transparent"
                        }

                        contentItem: Label {
                            text: closeButton.text
                            color: root.palette.windowText
                            horizontalAlignment: Text.AlignHCenter
                            verticalAlignment: Text.AlignVCenter
                        }
                    }
                }

                Rectangle {
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.bottom: parent.bottom
                    height: 1
                    color: Qt.alpha(root.palette.text, 0.1)
                }
            }

            Rectangle {
                id: missingParentBanner
                objectName: "threadMissingParentBanner"
                Layout.fillWidth: true
                visible: root.bridge.threadParentMissing
                implicitHeight: visible ? missingParentLabel.implicitHeight + 16 : 0
                color: root.palette.alternateBase

                Label {
                    id: missingParentLabel
                    anchors.fill: parent
                    anchors.leftMargin: 16
                    anchors.rightMargin: 16
                    anchors.topMargin: 8
                    anchors.bottomMargin: 8
                    text: qsTr("Original message not in loaded history")
                    wrapMode: Text.Wrap
                    font.italic: true
                    font.pointSize: Math.max(8, headerTitleLabel.font.pointSize * 0.9)
                    color: Qt.alpha(root.palette.windowText, 0.72)
                }

                Rectangle {
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.bottom: parent.bottom
                    height: 1
                    color: Qt.alpha(root.palette.text, 0.08)
                }
            }

            ListView {
                id: threadListView
                objectName: "threadListView"
                Layout.fillWidth: true
                Layout.fillHeight: true
                clip: true
                model: root.bridge.threadMessages
                spacing: 0
                boundsBehavior: Flickable.StopAtBounds
                flickDeceleration: 800
                maximumFlickVelocity: 5000

                property bool stickToBottom: true
                property bool programmaticScroll: false
                property real lastContentHeight: 0
                property real lastHeight: 0
                property real lastDistanceFromBottom: 0

                function distanceFromBottom(): real {
                    return Math.max(0, (originY + contentHeight) - (contentY + height))
                }

                function syncScrollMetrics(): void {
                    lastContentHeight = contentHeight
                    lastHeight = height
                    lastDistanceFromBottom = distanceFromBottom()
                }

                function scrollToBottom(): void {
                    if (count === 0 || !stickToBottom) {
                        programmaticScroll = false
                        syncScrollMetrics()
                        return
                    }
                    programmaticScroll = true
                    positionViewAtEnd()
                    syncScrollMetrics()
                    programmaticScroll = false
                }

                SmoothWheelHandler {
                    flickable: threadListView
                }

                header: Item {
                    width: threadListView.width
                    height: 8
                }

                footer: Item {
                    width: threadListView.width
                    height: 12
                }

                ScrollBar.vertical: ScrollBar {
                    id: threadScrollBar
                    policy: ScrollBar.AsNeeded

                    onPressedChanged: {
                        if (pressed && !threadListView.atYEnd) {
                            threadListView.stickToBottom = false
                        }
                    }

                    onPositionChanged: {
                        if (pressed && !threadListView.atYEnd) {
                            threadListView.stickToBottom = false
                        }
                    }
                }

                onAtYEndChanged: {
                    if (programmaticScroll) {
                        return
                    }
                    if (atYEnd) {
                        stickToBottom = true
                    }
                }

                // Clear stickToBottom whenever distance from bottom grows beyond content/viewport
                // layout growth (including trackpad pixel-delta scrolls that do not set dragging/moving).
                onContentYChanged: {
                    const dist = distanceFromBottom()
                    const growth = Math.max(0, contentHeight - lastContentHeight)
                                   + Math.max(0, lastHeight - height)
                    if (!programmaticScroll) {
                        if (atYEnd) {
                            stickToBottom = true
                        } else if (threadScrollBar.pressed || dragging || moving
                                   || dist > lastDistanceFromBottom + growth + 1.0) {
                            stickToBottom = false
                        }
                    }
                    lastDistanceFromBottom = dist
                }

                onCountChanged: {
                    if (stickToBottom && count > 0) {
                        Qt.callLater(scrollToBottom)
                    }
                }

                onContentHeightChanged: {
                    const dist = distanceFromBottom()
                    const growth = Math.max(0, contentHeight - lastContentHeight)
                                   + Math.max(0, lastHeight - height)
                    if (!programmaticScroll && !atYEnd
                            && (threadScrollBar.pressed || dragging || moving
                                || dist > lastDistanceFromBottom + growth + 1.0)) {
                        stickToBottom = false
                    }
                    lastContentHeight = contentHeight
                    lastDistanceFromBottom = dist
                    if (stickToBottom && count > 0) {
                        Qt.callLater(scrollToBottom)
                    }
                }

                onHeightChanged: {
                    lastHeight = height
                    lastDistanceFromBottom = distanceFromBottom()
                    if (stickToBottom && count > 0) {
                        Qt.callLater(scrollToBottom)
                    }
                }

                delegate: Column {
                    id: delegateRoot

                    required property int index
                    required property bool isLocal
                    required property double messageId
                    required property bool fromMe
                    required property string sender
                    required property bool showSender
                    required property bool showTimeHeader
                    required property string timeHeaderText
                    required property bool isGroupStart
                    required property bool isGroupEnd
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
                    required property string threadId
                    required property int threadReplyCount
                    required property bool isThreadRoot
                    required property bool showReplyQuote
                    required property bool showThreadFooter
                    required property string threadFooterText

                    width: threadListView.width
                    spacing: 0

                    RowLayout {
                        id: dividerRow
                        objectName: visible ? "threadDivider" : ""
                        visible: !root.bridge.threadParentMissing && delegateRoot.index === 1
                        width: delegateRoot.width
                        spacing: 10

                        Rectangle {
                            Layout.fillWidth: true
                            Layout.leftMargin: 16
                            implicitHeight: 1
                            color: Qt.alpha(root.palette.text, 0.14)
                        }

                        Label {
                            text: root.bridge.threadTitle
                            font.pointSize: Math.max(8, headerTitleLabel.font.pointSize * 0.85)
                            color: Qt.alpha(root.palette.text, 0.55)
                            Layout.topMargin: 8
                            Layout.bottomMargin: 6
                        }

                        Rectangle {
                            Layout.fillWidth: true
                            Layout.rightMargin: 16
                            implicitHeight: 1
                            color: Qt.alpha(root.palette.text, 0.14)
                        }
                    }

                    MessageBubble {
                        bridge: root.bridge
                        listWidth: threadListView.width
                        accentColor: root.accentColor
                        accentTextColor: root.accentTextColor
                        darkTheme: root.darkTheme
                        index: delegateRoot.index
                        isLocal: delegateRoot.isLocal
                        messageId: delegateRoot.messageId
                        fromMe: delegateRoot.fromMe
                        sender: delegateRoot.sender
                        showSender: delegateRoot.showSender
                        showTimeHeader: delegateRoot.showTimeHeader
                        timeHeaderText: delegateRoot.timeHeaderText
                        isGroupStart: delegateRoot.isGroupStart
                        isGroupEnd: delegateRoot.isGroupEnd
                        bodyText: delegateRoot.bodyText
                        isUnsent: delegateRoot.isUnsent
                        isUnsupported: delegateRoot.isUnsupported
                        edited: delegateRoot.edited
                        hasReply: delegateRoot.hasReply
                        replyText: delegateRoot.replyText
                        timeText: delegateRoot.timeText
                        reactions: delegateRoot.reactions
                        attachments: delegateRoot.attachments
                        hasSendState: delegateRoot.hasSendState
                        sendStateText: delegateRoot.sendStateText
                        canRetry: delegateRoot.canRetry
                        sendFailed: delegateRoot.sendFailed
                        deliveryText: delegateRoot.deliveryText
                        deliveryFailed: delegateRoot.deliveryFailed
                        isSearchMatch: delegateRoot.isSearchMatch
                        isCurrentSearchMatch: delegateRoot.isCurrentSearchMatch
                        threadId: delegateRoot.threadId
                        threadReplyCount: delegateRoot.threadReplyCount
                        isThreadRoot: delegateRoot.isThreadRoot
                        showReplyQuote: delegateRoot.showReplyQuote
                        showThreadFooter: delegateRoot.showThreadFooter
                        threadFooterText: delegateRoot.threadFooterText
                    }
                }
            }
        }
    }
}
