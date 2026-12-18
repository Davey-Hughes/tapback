pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

Rectangle {
    id: root

    required property SessionBridge bridge
    required property color accentColor
    required property color accentTextColor
    required property bool darkTheme
    property bool modalDialogOpen: false
    property bool searchCapturingEsc: false

    property bool stickToBottom: true
    property bool pendingBottomScroll: false
    property bool pendingSearchScroll: false
    property int pendingSearchRow: -1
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

    function openAttachDialog(): void {
        composeBar.openAttachDialog()
    }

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

    function scrollToMessageRow(row: int): void {
        if (!root.pendingSearchScroll || row !== root.pendingSearchRow) {
            return
        }
        if (row < 0 || row >= messageListView.count) {
            root.pendingSearchScroll = false
            root.pendingSearchRow = -1
            root.programmaticScroll = false
            return
        }
        root.programmaticScroll = true
        root.pendingBottomScroll = false
        root.stickToBottom = false
        messageListView.positionViewAtIndex(row, ListView.Center)
        root.syncScrollMetrics()
        root.programmaticScroll = false
        root.pendingSearchScroll = false
        root.pendingSearchRow = -1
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
        root.stickToBottom = messageListView.atYEnd && !root.bridge.hasNewer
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
            root.pendingSearchScroll = false
            root.pendingSearchRow = -1
        }

        function onDirectToChanged(): void {
            root.stickToBottom = true
            root.pendingBottomScroll = true
            root.prependInProgress = false
            root.pendingSearchScroll = false
            root.pendingSearchRow = -1
        }

        function onScrollToMessageRequested(row: int): void {
            root.stickToBottom = false
            root.pendingBottomScroll = false
            root.pendingSearchScroll = true
            root.pendingSearchRow = row
            Qt.callLater(() => root.scrollToMessageRow(row))
        }

        function onScrollToBottomRequested(): void {
            root.pendingSearchScroll = false
            root.pendingSearchRow = -1
            root.stickToBottom = true
            root.pendingBottomScroll = true
            Qt.callLater(root.scrollToBottom)
        }
    }

    Connections {
        target: root.bridge.messages

        function onModelAboutToBeReset(): void {
            root.prependInProgress = false
            root.pendingSearchScroll = false
            root.pendingSearchRow = -1
            root.stickToBottom = true
            root.pendingBottomScroll = true
            root.programmaticScroll = true
        }

        function onModelReset(): void {
            root.prependInProgress = false
            if (root.pendingSearchScroll) {
                root.stickToBottom = false
                root.pendingBottomScroll = false
                root.programmaticScroll = true
                root.syncScrollMetrics()
                const targetRow = root.pendingSearchRow
                Qt.callLater(() => root.scrollToMessageRow(targetRow))
                return
            }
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
            objectName: "conversationHeader"
            Layout.fillWidth: true
            implicitHeight: Math.max(
                38,
                Math.max(titleRow.implicitHeight,
                         directControlsRow.visible ? directControlsRow.implicitHeight : 0) + 10)
            color: root.palette.window

            Item {
                id: headerContent
                anchors.fill: parent
                anchors.leftMargin: 12
                anchors.rightMargin: 12

                RowLayout {
                    id: titleRow
                    readonly property real rightReserve: directControlsRow.visible
                                                         ? directControlsRow.width + 8
                                                         : 0
                    readonly property real maxRowWidth: Math.max(0, headerContent.width - rightReserve)

                    width: Math.min(implicitWidth, maxRowWidth)
                    x: Math.max(0, Math.min((headerContent.width - width) / 2, maxRowWidth - width))
                    anchors.verticalCenter: parent.verticalCenter
                    spacing: 6

                    Label {
                        id: toPrefixLabel
                        visible: root.hasConversation
                        text: qsTr("To:")
                        color: Qt.alpha(root.palette.windowText, 0.55)
                        Layout.alignment: Qt.AlignVCenter
                    }

                    AvatarBadge {
                        visible: root.hasConversation
                        initials: root.bridge.activeAvatarInitials
                        badgeColor: root.bridge.activeAvatarColor
                        size: 22
                        Layout.alignment: Qt.AlignVCenter
                    }

                    Label {
                        id: conversationTitleLabel
                        objectName: "conversationTitleLabel"
                        text: root.hasConversation && root.bridge.activeTitle !== ""
                              ? root.bridge.activeTitle
                              : qsTr("Select a chat")
                        font.bold: root.hasConversation
                        elide: Text.ElideRight
                        color: root.hasConversation
                               ? root.palette.windowText
                               : Qt.alpha(root.palette.windowText, 0.55)
                        Layout.fillWidth: true
                        Layout.minimumWidth: 0
                        Layout.maximumWidth: implicitWidth
                        Layout.alignment: Qt.AlignVCenter
                    }
                }

                RowLayout {
                    id: directControlsRow
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    visible: root.bridge.isDirect
                    spacing: 6

                    Rectangle {
                        id: directChatBadge
                        objectName: "directChatBadge"
                        radius: 5
                        color: Qt.alpha(root.accentColor, 0.16)
                        border.width: 1
                        border.color: Qt.alpha(root.accentColor, 0.4)
                        implicitWidth: directBadgeLabel.implicitWidth + 12
                        implicitHeight: directBadgeLabel.implicitHeight + 6
                        Layout.alignment: Qt.AlignVCenter

                        Label {
                            id: directBadgeLabel
                            anchors.centerIn: parent
                            text: qsTr("New chat")
                            font.pointSize: Math.max(8, conversationTitleLabel.font.pointSize * 0.85)
                            color: root.palette.windowText
                        }
                    }

                    Button {
                        id: closeDirectButton
                        objectName: "closeDirectButton"
                        flat: true
                        hoverEnabled: true
                        padding: 0
                        implicitWidth: Math.max(44, closeDirectLabel.implicitWidth + 14)
                        implicitHeight: Math.max(24, closeDirectLabel.implicitHeight + 6)
                        text: qsTr("Close")
                        Layout.alignment: Qt.AlignVCenter
                        onClicked: root.bridge.closeDirectChat()

                        background: Rectangle {
                            radius: 6
                            color: closeDirectButton.hovered
                                   ? Qt.alpha(root.palette.text, 0.08)
                                   : "transparent"
                        }

                        contentItem: Label {
                            id: closeDirectLabel
                            text: closeDirectButton.text
                            color: root.palette.windowText
                            horizontalAlignment: Text.AlignHCenter
                            verticalAlignment: Text.AlignVCenter
                        }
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

        Rectangle {
            id: searchMatchBar
            objectName: "searchMatchBar"
            Layout.fillWidth: true
            visible: root.hasConversation && root.bridge.activeSearchQuery !== ""
            implicitHeight: visible ? Math.max(36, searchMatchRow.implicitHeight + 8) : 0
            color: Qt.alpha(root.accentColor, 0.1)

            RowLayout {
                id: searchMatchRow
                anchors.fill: parent
                anchors.leftMargin: 16
                anchors.rightMargin: 10
                spacing: 4

                Label {
                    id: searchMatchLabel
                    objectName: "searchMatchLabel"
                    elide: Text.ElideRight
                    color: root.palette.windowText
                    Layout.fillWidth: true
                    Layout.minimumWidth: 0
                    text: {
                        if (root.bridge.searchMatchCount === 0) {
                            return qsTr("Search: \"%1\" · No matches")
                                .arg(root.bridge.activeSearchQuery)
                        }
                        if (root.bridge.currentSearchMatchIndex >= 0) {
                            return qsTr("Search: \"%1\" · %2/%3")
                                .arg(root.bridge.activeSearchQuery)
                                .arg(root.bridge.currentSearchMatchIndex + 1)
                                .arg(root.bridge.searchMatchCount)
                        }
                        return qsTr("Search: \"%1\" · %2 matches")
                            .arg(root.bridge.activeSearchQuery)
                            .arg(root.bridge.searchMatchCount)
                    }
                }

                Button {
                    id: prevMatchButton
                    objectName: "prevMatchButton"
                    flat: true
                    hoverEnabled: true
                    padding: 0
                    implicitWidth: 26
                    implicitHeight: 24
                    text: "↑"
                    enabled: root.bridge.searchMatchCount > 0
                    Accessible.name: qsTr("Previous match")
                    onClicked: root.bridge.stepSearchMatch(false)

                    background: Rectangle {
                        radius: 6
                        color: prevMatchButton.enabled && prevMatchButton.hovered
                               ? Qt.alpha(root.palette.text, 0.08)
                               : "transparent"
                    }

                    contentItem: Label {
                        text: prevMatchButton.text
                        color: prevMatchButton.enabled
                               ? root.palette.windowText
                               : Qt.alpha(root.palette.windowText, 0.35)
                        horizontalAlignment: Text.AlignHCenter
                        verticalAlignment: Text.AlignVCenter
                    }
                }

                Button {
                    id: nextMatchButton
                    objectName: "nextMatchButton"
                    flat: true
                    hoverEnabled: true
                    padding: 0
                    implicitWidth: 26
                    implicitHeight: 24
                    text: "↓"
                    enabled: root.bridge.searchMatchCount > 0
                    Accessible.name: qsTr("Next match")
                    onClicked: root.bridge.stepSearchMatch(true)

                    background: Rectangle {
                        radius: 6
                        color: nextMatchButton.enabled && nextMatchButton.hovered
                               ? Qt.alpha(root.palette.text, 0.08)
                               : "transparent"
                    }

                    contentItem: Label {
                        text: nextMatchButton.text
                        color: nextMatchButton.enabled
                               ? root.palette.windowText
                               : Qt.alpha(root.palette.windowText, 0.35)
                        horizontalAlignment: Text.AlignHCenter
                        verticalAlignment: Text.AlignVCenter
                    }
                }

                Button {
                    id: clearSearchButton
                    objectName: "clearSearchButton"
                    flat: true
                    hoverEnabled: true
                    padding: 0
                    implicitWidth: 26
                    implicitHeight: 24
                    text: "×"
                    Accessible.name: qsTr("Clear search highlights")
                    onClicked: root.bridge.clearSearchHighlight()

                    background: Rectangle {
                        radius: 6
                        color: clearSearchButton.hovered
                               ? Qt.alpha(root.palette.text, 0.08)
                               : "transparent"
                    }

                    contentItem: Label {
                        text: clearSearchButton.text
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
                color: Qt.alpha(root.accentColor, 0.32)
            }
        }

        Item {
            Layout.fillWidth: true
            Layout.fillHeight: true

            ColumnLayout {
                anchors.fill: parent
                spacing: 0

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
                        spacing: 0
                        boundsBehavior: Flickable.StopAtBounds
                        flickDeceleration: 800
                        maximumFlickVelocity: 5000

                        SmoothWheelHandler {
                            flickable: messageListView
                        }

                        TapHandler {
                            enabled: root.hasConversation && !root.bridge.readOnly
                            onTapped: composeBar.focusInput()
                        }

                        header: Item {
                            id: loadOlderHeader
                            width: messageListView.width
                            visible: root.hasConversation && root.bridge.hasOlder
                            height: visible ? loadOlderButton.implicitHeight + 12 : 0

                            Button {
                                id: loadOlderButton
                                objectName: "loadOlderButton"
                                anchors.centerIn: parent
                                enabled: !root.bridge.loadingOlder
                                hoverEnabled: true
                                padding: 0
                                implicitWidth: loadOlderLabel.implicitWidth + 24
                                implicitHeight: Math.max(24, loadOlderLabel.implicitHeight + 8)
                                text: root.bridge.loadingOlder
                                      ? qsTr("Loading older messages…")
                                      : qsTr("Load older messages")
                                onClicked: root.bridge.loadOlder()

                                background: Rectangle {
                                    radius: height / 2
                                    color: loadOlderButton.hovered && loadOlderButton.enabled
                                           ? Qt.alpha(root.palette.text, 0.1)
                                           : (root.darkTheme
                                              ? Qt.rgba(1, 1, 1, 0.06)
                                              : Qt.rgba(0, 0, 0, 0.045))
                                    border.width: 1
                                    border.color: Qt.alpha(root.palette.text, 0.12)
                                }

                                contentItem: Label {
                                    id: loadOlderLabel
                                    text: loadOlderButton.text
                                    font.pointSize: Math.max(8, conversationTitleLabel.font.pointSize * 0.88)
                                    color: loadOlderButton.enabled
                                           ? Qt.alpha(root.palette.windowText, 0.82)
                                           : Qt.alpha(root.palette.windowText, 0.48)
                                    horizontalAlignment: Text.AlignHCenter
                                    verticalAlignment: Text.AlignVCenter
                                }
                            }
                        }

                        // Keep breathing room between the latest bubble and the compose bar
                        // as part of contentHeight so positionViewAtEnd() and atYEnd stay exact.
                        footer: Item {
                            objectName: "messageListBottomSpacer"
                            width: messageListView.width
                            height: 14
                        }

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
                                    && !root.pendingSearchScroll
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
                            if (atYEnd && !root.bridge.hasNewer) {
                                root.stickToBottom = true
                            }
                            root.bridge.atBottom = atYEnd
                            if (atYEnd && !atYBeginning && !root.pendingBottomScroll
                                    && !root.pendingSearchScroll
                                    && root.bridge.hasNewer && !root.bridge.loadingNewer) {
                                root.bridge.loadNewer()
                            }
                        }

                        // Clear stickToBottom whenever distance from bottom grows beyond content/viewport
                        // layout growth (so scrolling up into unrealized delegates never snaps back).
                        onContentYChanged: {
                            const dist = root.distanceFromBottom()
                            const growth = Math.max(0, contentHeight - root.lastContentHeight)
                                           + Math.max(0, root.lastHeight - height)
                            if (!root.programmaticScroll && !root.prependInProgress) {
                                if (atYEnd) {
                                    if (!root.bridge.hasNewer) {
                                        root.stickToBottom = true
                                    }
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
                            accentColor: root.accentColor
                            accentTextColor: root.accentTextColor
                            darkTheme: root.darkTheme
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

                    ColumnLayout {
                        id: directEmptyPlaceholder
                        objectName: "directEmptyPlaceholder"
                        anchors.centerIn: parent
                        width: Math.min(360, parent.width - 48)
                        spacing: 6
                        visible: root.bridge.isDirect && messageListView.count === 0

                        Label {
                            Layout.fillWidth: true
                            horizontalAlignment: Text.AlignHCenter
                            wrapMode: Text.Wrap
                            font.bold: true
                            text: root.bridge.directTo !== ""
                                  ? qsTr("New conversation with %1").arg(root.bridge.directTo)
                                  : qsTr("New conversation")
                            color: root.palette.windowText
                        }

                        Label {
                            Layout.fillWidth: true
                            horizontalAlignment: Text.AlignHCenter
                            wrapMode: Text.Wrap
                            text: qsTr("Send a message or attach a file below to start this chat.")
                            color: Qt.alpha(root.palette.text, 0.6)
                        }
                    }
                }

                Rectangle {
                    id: jumpToLatestBanner
                    objectName: "jumpToLatestBanner"
                    Layout.fillWidth: true
                    visible: root.hasConversation && root.bridge.hasNewer
                    implicitHeight: visible ? Math.max(38, jumpToLatestRow.implicitHeight + 8) : 0
                    color: root.palette.alternateBase

                    Rectangle {
                        anchors.left: parent.left
                        anchors.right: parent.right
                        anchors.top: parent.top
                        height: 1
                        color: Qt.alpha(root.palette.text, 0.1)
                    }

                    RowLayout {
                        id: jumpToLatestRow
                        anchors.fill: parent
                        anchors.leftMargin: 16
                        anchors.rightMargin: 12
                        spacing: 12

                        Label {
                            text: qsTr("Viewing older history")
                            color: Qt.alpha(root.palette.windowText, 0.72)
                            elide: Text.ElideRight
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                        }

                        Button {
                            id: jumpToLatestButton
                            objectName: "jumpToLatestButton"
                            flat: true
                            hoverEnabled: true
                            padding: 0
                            implicitWidth: jumpToLatestLabel.implicitWidth + 16
                            implicitHeight: Math.max(24, jumpToLatestLabel.implicitHeight + 6)
                            enabled: !root.bridge.loadingNewer
                            text: root.bridge.loadingNewer
                                  ? qsTr("Loading newer…")
                                  : qsTr("Jump to latest")
                            onClicked: {
                                root.stickToBottom = true
                                root.pendingBottomScroll = true
                                root.bridge.jumpToLatest()
                            }

                            background: Rectangle {
                                radius: 6
                                color: jumpToLatestButton.enabled && jumpToLatestButton.hovered
                                       ? Qt.alpha(root.accentColor, 0.14)
                                       : "transparent"
                            }

                            contentItem: Label {
                                id: jumpToLatestLabel
                                text: jumpToLatestButton.text
                                font.bold: true
                                color: jumpToLatestButton.enabled
                                       ? root.accentColor
                                       : Qt.alpha(root.palette.windowText, 0.48)
                                horizontalAlignment: Text.AlignHCenter
                                verticalAlignment: Text.AlignVCenter
                            }
                        }
                    }
                }

                ComposeBar {
                    id: composeBar
                    objectName: "composeBar"
                    bridge: root.bridge
                    accentColor: root.accentColor
                    accentTextColor: root.accentTextColor
                    Layout.fillWidth: true
                    visible: root.hasConversation
                }
            }

            ThreadOverlay {
                id: threadOverlay
                anchors.fill: parent
                bridge: root.bridge
                accentColor: root.accentColor
                accentTextColor: root.accentTextColor
                darkTheme: root.darkTheme
                modalDialogOpen: root.modalDialogOpen
                searchCapturingEsc: root.searchCapturingEsc
            }

            DropArea {
                id: attachmentDropArea
                objectName: "attachmentDropArea"
                anchors.fill: parent
                z: 10
                enabled: root.hasConversation && root.bridge.canSend && !root.bridge.readOnly
                keys: ["text/uri-list"]

                property bool draggingUrls: false

                onEnabledChanged: {
                    if (!enabled) {
                        draggingUrls = false
                    }
                }

                onEntered: (drag) => {
                    if (drag.hasUrls) {
                        draggingUrls = true
                        drag.acceptProposedAction()
                    } else {
                        draggingUrls = false
                        drag.accepted = false
                    }
                }

                onExited: draggingUrls = false

                onDropped: (drop) => {
                    draggingUrls = false
                    if (drop.hasUrls) {
                        drop.acceptProposedAction()
                        root.bridge.stageDroppedUrls(drop.urls)
                    }
                }

                Rectangle {
                    id: dropOverlay
                    objectName: "dropOverlay"
                    anchors.fill: parent
                    anchors.margins: 10
                    radius: 12
                    visible: attachmentDropArea.containsDrag && attachmentDropArea.draggingUrls
                    color: Qt.alpha(root.palette.window, 0.88)
                    border.width: 2
                    border.color: root.accentColor
                    z: 10

                    Rectangle {
                        anchors.centerIn: parent
                        radius: 10
                        color: Qt.alpha(root.accentColor, 0.14)
                        border.width: 1
                        border.color: Qt.alpha(root.accentColor, 0.45)
                        implicitWidth: dropOverlayLabel.implicitWidth + 32
                        implicitHeight: dropOverlayLabel.implicitHeight + 20

                        Label {
                            id: dropOverlayLabel
                            anchors.centerIn: parent
                            text: qsTr("Drop file to attach")
                            font.bold: true
                            color: root.palette.windowText
                        }
                    }
                }
            }
        }
    }
}
