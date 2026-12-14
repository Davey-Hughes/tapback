pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

Rectangle {
    id: root

    required property SessionBridge bridge

    property bool stickToBottom: true
    property bool pendingBottomScroll: false
    property bool prependInProgress: false
    property bool programmaticScroll: false
    property int prependAnchorIndex: 0
    property real prependAnchorOffset: 0
    property real lastContentY: 0
    property real lastContentHeight: 0
    property real lastHeight: 0
    property real lastDistanceFromBottom: 0

    readonly property bool hasConversation: root.bridge.hasActiveChat || root.bridge.isDirect

    color: root.palette.base
    clip: true

    function distanceFromBottom(): real {
        return Math.max(0, (messageListView.originY + messageListView.contentHeight)
                           - (messageListView.contentY + messageListView.height))
    }

    function syncScrollMetrics(): void {
        root.lastContentY = messageListView.contentY
        root.lastContentHeight = messageListView.contentHeight
        root.lastHeight = messageListView.height
        root.lastDistanceFromBottom = root.distanceFromBottom()
    }

    function scrollToBottom(): void {
        if (messageListView.count === 0) {
            root.pendingBottomScroll = false
            root.programmaticScroll = false
            root.bridge.atBottom = true
            return
        }
        if (!root.stickToBottom) {
            root.pendingBottomScroll = false
            root.programmaticScroll = false
            return
        }
        root.programmaticScroll = true
        root.pendingBottomScroll = false
        messageListView.positionViewAtEnd()
        root.syncScrollMetrics()
        root.programmaticScroll = false
        root.bridge.atBottom = messageListView.atYEnd
    }

    function findTopVisibleIndex(): int {
        if (messageListView.count <= 0) {
            return 0
        }
        const probeX = messageListView.contentX + 16
        const maxOffset = Math.max(0, messageListView.height - 1)
        const offsets = [4, 8, 16, 32, 64]
        for (let i = 0; i < offsets.length; ++i) {
            const probeY = messageListView.contentY + Math.min(offsets[i], maxOffset)
            const idx = messageListView.indexAt(probeX, probeY)
            if (idx >= 0) {
                return idx
            }
        }
        return 0
    }

    function restorePrependScroll(addedCount: int): void {
        if (addedCount <= 0 || messageListView.count === 0) {
            root.prependInProgress = false
            return
        }
        const targetIndex = Math.min(messageListView.count - 1,
                                     addedCount + Math.max(0, root.prependAnchorIndex))
        root.programmaticScroll = true
        messageListView.positionViewAtIndex(targetIndex, ListView.Beginning)
        if (root.prependAnchorOffset !== 0) {
            const minY = messageListView.originY
            const maxY = Math.max(minY, messageListView.originY + messageListView.contentHeight
                                        - messageListView.height)
            messageListView.contentY = Math.max(minY, Math.min(maxY,
                messageListView.contentY - root.prependAnchorOffset))
        }
        root.syncScrollMetrics()
        root.stickToBottom = messageListView.atYEnd
        root.bridge.atBottom = messageListView.atYEnd
        root.programmaticScroll = false
        root.prependInProgress = false
    }

    Connections {
        target: root.bridge

        function onActiveChatIdChanged(): void {
            root.stickToBottom = true
            root.pendingBottomScroll = true
            root.prependInProgress = false
        }

        function onDirectToChanged(): void {
            root.stickToBottom = true
            root.pendingBottomScroll = true
            root.prependInProgress = false
        }
    }

    Connections {
        target: root.bridge.messages

        function onModelAboutToBeReset(): void {
            root.prependInProgress = false
            root.stickToBottom = true
            root.pendingBottomScroll = true
            root.programmaticScroll = true
        }

        function onModelReset(): void {
            root.prependInProgress = false
            root.stickToBottom = true
            root.pendingBottomScroll = true
            root.programmaticScroll = true
            root.syncScrollMetrics()
            Qt.callLater(root.scrollToBottom)
        }

        function onRowsAboutToBeInserted(parent: var, first: int, last: int): void {
            if (first === 0 && messageListView.count > 0) {
                root.prependInProgress = true
                root.pendingBottomScroll = false
                root.prependAnchorIndex = root.findTopVisibleIndex()
                const item = messageListView.itemAtIndex(root.prependAnchorIndex)
                root.prependAnchorOffset = item ? (item.y - messageListView.contentY) : 0
            } else if (root.stickToBottom) {
                root.pendingBottomScroll = true
            }
        }

        function onRowsInserted(parent: var, first: int, last: int): void {
            if (!root.prependInProgress && root.stickToBottom) {
                root.pendingBottomScroll = true
                Qt.callLater(root.scrollToBottom)
            }
        }

        function onPrependedRows(addedCount: int): void {
            root.restorePrependScroll(addedCount)
        }
    }

    ColumnLayout {
        anchors.fill: parent
        spacing: 0

        Rectangle {
            id: conversationHeader
            Layout.fillWidth: true
            implicitHeight: Math.max(44, titleRow.implicitHeight + 12)
            color: root.palette.window

            RowLayout {
                id: titleRow
                anchors.fill: parent
                anchors.leftMargin: 16
                anchors.rightMargin: 16

                Label {
                    id: conversationTitleLabel
                    objectName: "conversationTitleLabel"
                    text: root.hasConversation && root.bridge.activeTitle !== ""
                          ? root.bridge.activeTitle
                          : qsTr("Select a chat")
                    font.bold: true
                    elide: Text.ElideRight
                    color: root.hasConversation
                           ? root.palette.windowText
                           : Qt.alpha(root.palette.windowText, 0.65)
                    Layout.fillWidth: true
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
            id: loadOlderBanner
            objectName: "loadOlderBanner"
            Layout.fillWidth: true
            visible: root.hasConversation && root.bridge.hasOlder
            implicitHeight: visible ? loadOlderButton.implicitHeight + 8 : 0
            color: root.palette.alternateBase

            Button {
                id: loadOlderButton
                objectName: "loadOlderButton"
                anchors.centerIn: parent
                flat: true
                enabled: !root.bridge.loadingOlder
                text: root.bridge.loadingOlder
                      ? qsTr("Loading older messages…")
                      : qsTr("Load older")
                onClicked: root.bridge.loadOlder()
            }

            Rectangle {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.bottom: parent.bottom
                height: 1
                color: Qt.alpha(root.palette.text, 0.1)
            }
        }

        Item {
            Layout.fillWidth: true
            Layout.fillHeight: true

            ListView {
                id: messageListView
                objectName: "messageListView"
                anchors.fill: parent
                visible: root.hasConversation
                clip: true
                model: root.bridge.messages
                spacing: 2
                boundsBehavior: Flickable.StopAtBounds

                ScrollBar.vertical: ScrollBar {
                    id: verticalScrollBar
                    objectName: "messageScrollBar"
                    policy: ScrollBar.AsNeeded

                    onPressedChanged: {
                        if (pressed && !messageListView.atYEnd) {
                            root.stickToBottom = false
                            root.pendingBottomScroll = false
                            root.bridge.atBottom = false
                        }
                    }

                    onPositionChanged: {
                        if (pressed && !messageListView.atYEnd) {
                            root.stickToBottom = false
                            root.pendingBottomScroll = false
                            root.bridge.atBottom = false
                        }
                    }
                }

                onAtYBeginningChanged: {
                    if (atYBeginning && !atYEnd && !root.prependInProgress
                            && !root.programmaticScroll && !root.pendingBottomScroll
                            && root.bridge.hasOlder && !root.bridge.loadingOlder) {
                        root.stickToBottom = false
                        root.bridge.atBottom = false
                        root.bridge.loadOlder()
                    }
                }

                onAtYEndChanged: {
                    if (root.prependInProgress || root.programmaticScroll) {
                        return
                    }
                    if (atYEnd) {
                        root.stickToBottom = true
                    }
                    root.bridge.atBottom = atYEnd
                }

                // Clear stickToBottom whenever distance from bottom grows beyond content/viewport
                // layout growth (so scrolling up into unrealized delegates never snaps back).
                onContentYChanged: {
                    const dist = root.distanceFromBottom()
                    const growth = Math.max(0, contentHeight - root.lastContentHeight)
                                   + Math.max(0, root.lastHeight - height)
                    if (!root.programmaticScroll && !root.prependInProgress) {
                        if (atYEnd) {
                            root.stickToBottom = true
                            root.bridge.atBottom = true
                        } else if (verticalScrollBar.pressed || dragging || moving
                                   || dist > root.lastDistanceFromBottom + growth + 1.0) {
                            root.stickToBottom = false
                            root.pendingBottomScroll = false
                            root.bridge.atBottom = false
                        }
                    }
                    root.lastContentY = contentY
                    root.lastDistanceFromBottom = dist
                }

                onContentHeightChanged: {
                    const dist = root.distanceFromBottom()
                    const growth = Math.max(0, contentHeight - root.lastContentHeight)
                                   + Math.max(0, root.lastHeight - height)
                    if (!root.programmaticScroll && !root.prependInProgress && !atYEnd
                            && (verticalScrollBar.pressed || dragging || moving
                                || dist > root.lastDistanceFromBottom + growth + 1.0)) {
                        root.stickToBottom = false
                        root.pendingBottomScroll = false
                        root.bridge.atBottom = false
                    }
                    root.lastContentHeight = contentHeight
                    root.lastDistanceFromBottom = dist
                    if (root.stickToBottom && !root.prependInProgress) {
                        root.pendingBottomScroll = true
                        Qt.callLater(root.scrollToBottom)
                    }
                }

                onHeightChanged: {
                    root.lastHeight = height
                    root.lastDistanceFromBottom = root.distanceFromBottom()
                    if (root.stickToBottom && !root.prependInProgress) {
                        root.pendingBottomScroll = true
                        Qt.callLater(root.scrollToBottom)
                    }
                }

                delegate: MessageBubble {
                    bridge: root.bridge
                    listWidth: messageListView.width
                }
            }

            Label {
                id: emptyChatPlaceholder
                objectName: "emptyChatPlaceholder"
                anchors.centerIn: parent
                visible: !root.hasConversation
                text: qsTr("Select a chat")
                color: Qt.alpha(root.palette.text, 0.55)
            }
        }

        Rectangle {
            id: jumpToLatestBanner
            objectName: "jumpToLatestBanner"
            Layout.fillWidth: true
            visible: root.hasConversation && root.bridge.hasNewer
            implicitHeight: visible ? jumpToLatestButton.implicitHeight + 8 : 0
            color: root.palette.alternateBase

            Rectangle {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.top: parent.top
                height: 1
                color: Qt.alpha(root.palette.text, 0.1)
            }

            Button {
                id: jumpToLatestButton
                objectName: "jumpToLatestButton"
                anchors.centerIn: parent
                flat: true
                enabled: !root.bridge.loadingNewer
                text: root.bridge.loadingNewer ? qsTr("Loading newer…") : qsTr("Jump to latest")
                onClicked: root.bridge.jumpToLatest()
            }
        }

        ComposeBar {
            id: composeBar
            objectName: "composeBar"
            bridge: root.bridge
            Layout.fillWidth: true
            visible: root.hasConversation
        }
    }
}
