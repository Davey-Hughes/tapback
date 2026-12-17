pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

Rectangle {
    id: root

    required property SessionBridge bridge
    required property bool darkTheme
    required property color accentColor
    required property color accentTextColor
    property bool menuOpen: false

    readonly property bool searchActive: chatSearchField.text.trim().length > 0
    readonly property bool hasSearchText: chatSearchField.text.length > 0
    readonly property bool searchFocused: chatSearchField.activeFocus
                                          || searchResultsView.activeFocus
    readonly property int chatRowHeight: Math.max(60, Math.ceil(chatRowMetrics.height * 2 + 18))
    readonly property bool showSearchStatus: root.searchActive
                                             && (root.bridge.search.searching
                                                 || root.bridge.search.unsupported
                                                 || root.bridge.search.errorText !== ""
                                                 || searchResultsView.count === 0)

    signal openNewChatRequested()
    signal openMenuRequested(Item anchor)

    color: root.palette.window
    clip: true

    onChatRowHeightChanged: Qt.callLater(root.reportVisibleChatRange)

    FontMetrics {
        id: chatRowMetrics
        font: chatSearchField.font
    }

    function focusSearch(): void {
        chatSearchField.forceActiveFocus()
        chatSearchField.selectAll()
    }

    function clearInlineSearch(keepFocus: bool): void {
        chatSearchField.text = ""
        root.bridge.cancelSearch()
        if (keepFocus) {
            chatSearchField.forceActiveFocus()
        }
    }

    function moveSearchSelection(delta: int): void {
        if (searchResultsView.count <= 0) {
            searchResultsView.currentIndex = -1
            return
        }
        const base = searchResultsView.currentIndex < 0 ? 0 : searchResultsView.currentIndex
        const next = Math.max(0, Math.min(searchResultsView.count - 1, base + delta))
        searchResultsView.currentIndex = next
        searchResultsView.positionViewAtIndex(next, ListView.Contain)
    }

    function activateSearchRow(row: int): void {
        if (row < 0 || row >= searchResultsView.count) {
            return
        }
        // Snapshot row kind before openSearchRow() resets SearchModel for chat hits.
        const isMessage = row >= root.bridge.search.chatMatchCount
        searchResultsView.currentIndex = row
        root.bridge.openSearchRow(row)
        if (!isMessage) {
            root.clearInlineSearch(false)
        }
    }

    function confirmSearchSelection(): void {
        if (searchResultsView.count > 0 && searchResultsView.currentIndex >= 0) {
            root.activateSearchRow(searchResultsView.currentIndex)
            return
        }
        if (chatSearchField.text.trim().length > 0) {
            root.bridge.submitSearchNow()
        }
    }

    function handleSearchNavigationKey(event: KeyEvent): void {
        if (event.key === Qt.Key_Escape) {
            if (chatSearchField.text.length > 0) {
                event.accepted = true
                root.clearInlineSearch(true)
            } else {
                // Leave Esc unaccepted when empty so Main's clearSearchShortcut can clear highlights.
                event.accepted = false
            }
            return
        }
        if (!root.searchActive) {
            return
        }
        if (event.key === Qt.Key_Up
                || (event.key === Qt.Key_P && (event.modifiers & Qt.ControlModifier))) {
            event.accepted = true
            root.moveSearchSelection(-1)
        } else if (event.key === Qt.Key_Down
                   || (event.key === Qt.Key_N && (event.modifiers & Qt.ControlModifier))) {
            event.accepted = true
            root.moveSearchSelection(1)
        } else if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter) {
            event.accepted = true
            root.confirmSearchSelection()
        }
    }

    function reportVisibleChatRange(): void {
        if (!chatListView.visible || chatListView.height <= 0 || root.chatRowHeight <= 0) {
            return
        }
        if (chatListView.count <= 0) {
            root.bridge.setVisibleChatRange(0, 0)
            return
        }
        const offsetY = Math.max(0, chatListView.contentY - chatListView.originY)
        const firstRow = Math.min(
            chatListView.count - 1,
            Math.max(0, Math.floor(offsetY / root.chatRowHeight))
        )
        const lastRow = Math.min(
            chatListView.count - 1,
            Math.floor(Math.max(0, offsetY + chatListView.height - 1) / root.chatRowHeight)
        )
        const visibleCount = Math.max(0, lastRow - firstRow + 1)
        root.bridge.setVisibleChatRange(firstRow, visibleCount)
    }

    Connections {
        target: root.bridge

        function onKnownContactsOnlyChanged(): void {
            knownFilterButton.checked = root.bridge.knownContactsOnly
        }
    }

    Connections {
        target: root.bridge.search

        function onModelReset(): void {
            if (searchResultsView.count <= 0) {
                searchResultsView.currentIndex = -1
            } else if (searchResultsView.currentIndex < 0
                       || searchResultsView.currentIndex >= searchResultsView.count) {
                searchResultsView.currentIndex = 0
            }
        }
    }

    ColumnLayout {
        anchors.fill: parent
        spacing: 0

        Rectangle {
            id: headerBar
            Layout.fillWidth: true
            implicitHeight: Math.max(38, headerRow.implicitHeight + 10)
            color: root.palette.window

            RowLayout {
                id: headerRow
                anchors.fill: parent
                anchors.leftMargin: 8
                anchors.rightMargin: 8
                spacing: 4

                TextField {
                    id: chatSearchField
                    objectName: "chatSearchField"
                    Layout.fillWidth: true
                    Layout.minimumWidth: 0
                    Layout.minimumHeight: Math.max(26, clearChatSearchButton.implicitHeight + 4)
                    Layout.alignment: Qt.AlignVCenter
                    placeholderText: qsTr("Search")
                    selectByMouse: true
                    leftPadding: 24
                    rightPadding: clearChatSearchButton.visible
                                  ? clearChatSearchButton.width + 8
                                  : 8
                    topPadding: 4
                    bottomPadding: 4

                    background: Rectangle {
                        radius: 8
                        color: root.darkTheme
                               ? Qt.rgba(1, 1, 1, 0.08)
                               : Qt.rgba(0, 0, 0, 0.05)
                        border.width: chatSearchField.activeFocus ? 1.5 : 1
                        border.color: chatSearchField.activeFocus
                                      ? root.accentColor
                                      : Qt.alpha(root.palette.text, 0.14)
                    }

                    Item {
                        anchors.left: parent.left
                        anchors.leftMargin: 8
                        anchors.verticalCenter: parent.verticalCenter
                        width: 12
                        height: 12

                        Rectangle {
                            x: 0
                            y: 0
                            width: 9
                            height: 9
                            radius: 4.5
                            color: "transparent"
                            border.width: 1.5
                            border.color: Qt.alpha(root.palette.windowText, 0.55)
                        }

                        Rectangle {
                            x: 7.5
                            y: 7.5
                            width: 4.5
                            height: 1.5
                            radius: 0.75
                            rotation: 45
                            transformOrigin: Item.Left
                            color: Qt.alpha(root.palette.windowText, 0.55)
                        }
                    }

                    onTextChanged: {
                        root.bridge.setSearchQuery(text)
                        searchResultsView.currentIndex = searchResultsView.count > 0 ? 0 : -1
                    }

                    Keys.onPressed: (event) => root.handleSearchNavigationKey(event)

                    Button {
                        id: clearChatSearchButton
                        objectName: "clearChatSearchButton"
                        readonly property real targetSide: {
                            const desired = Math.max(22, clearChatSearchButton.implicitHeight)
                            if (chatSearchField.height <= 4) {
                                return desired
                            }
                            return Math.max(18, Math.min(chatSearchField.height - 4, desired))
                        }
                        anchors.right: parent.right
                        anchors.verticalCenter: parent.verticalCenter
                        anchors.rightMargin: 4
                        implicitWidth: Math.max(20, Math.round(implicitContentWidth + 6))
                        implicitHeight: Math.max(20, Math.round(implicitContentHeight + 2))
                        width: targetSide
                        height: targetSide
                        padding: 0
                        flat: true
                        text: "×"
                        visible: chatSearchField.text.length > 0
                        Accessible.name: qsTr("Clear search")
                        onClicked: root.clearInlineSearch(true)

                        background: Rectangle {
                            radius: clearChatSearchButton.width / 2
                            color: clearChatSearchButton.hovered
                                   ? Qt.alpha(root.palette.text, 0.1)
                                   : "transparent"
                        }

                        contentItem: Label {
                            text: clearChatSearchButton.text
                            color: Qt.alpha(root.palette.windowText,
                                            clearChatSearchButton.hovered ? 0.95 : 0.65)
                            horizontalAlignment: Text.AlignHCenter
                            verticalAlignment: Text.AlignVCenter
                        }
                    }
                }

                Button {
                    id: knownFilterButton
                    objectName: "knownFilterButton"
                    Layout.preferredWidth: Math.max(26, Math.round(chatSearchField.implicitHeight))
                    Layout.preferredHeight: Math.max(26, Math.round(chatSearchField.implicitHeight))
                    Layout.alignment: Qt.AlignVCenter
                    padding: 0
                    checkable: true
                    checked: root.bridge.knownContactsOnly
                    Accessible.name: qsTr("Known contacts only")
                    ToolTip.visible: hovered && !pressed
                    ToolTip.delay: 400
                    ToolTip.text: qsTr("Known contacts only")
                    onToggled: root.bridge.setKnownContactsOnly(checked)

                    background: Rectangle {
                        radius: 6
                        color: knownFilterButton.checked
                               ? Qt.alpha(root.accentColor, 0.18)
                               : (knownFilterButton.hovered
                                  ? Qt.alpha(root.palette.text, 0.08)
                                  : "transparent")
                        border.width: knownFilterButton.checked ? 1 : 0
                        border.color: Qt.alpha(root.accentColor, 0.5)
                    }

                    contentItem: Item {
                        Column {
                            anchors.centerIn: parent
                            spacing: 1.5

                            Rectangle {
                                anchors.horizontalCenter: parent.horizontalCenter
                                width: 5
                                height: 5
                                radius: 2.5
                                color: knownFilterButton.checked
                                       ? root.accentColor
                                       : root.palette.windowText
                            }

                            Rectangle {
                                anchors.horizontalCenter: parent.horizontalCenter
                                width: 11
                                height: 6
                                topLeftRadius: 5
                                topRightRadius: 5
                                bottomLeftRadius: 2
                                bottomRightRadius: 2
                                color: knownFilterButton.checked
                                       ? root.accentColor
                                       : root.palette.windowText
                            }
                        }
                    }
                }

                Button {
                    id: newChatButton
                    objectName: "newChatButton"
                    Layout.preferredWidth: Math.max(26, Math.round(chatSearchField.implicitHeight))
                    Layout.preferredHeight: Math.max(26, Math.round(chatSearchField.implicitHeight))
                    Layout.alignment: Qt.AlignVCenter
                    padding: 0
                    flat: true
                    text: "✎"
                    Accessible.name: qsTr("New chat")
                    ToolTip.visible: hovered && !pressed
                    ToolTip.delay: 400
                    ToolTip.text: qsTr("New chat (Ctrl+T)")
                    onClicked: root.openNewChatRequested()

                    background: Rectangle {
                        radius: 6
                        color: newChatButton.hovered
                               ? Qt.alpha(root.palette.text, 0.08)
                               : "transparent"
                    }

                    contentItem: Label {
                        text: newChatButton.text
                        color: root.palette.windowText
                        horizontalAlignment: Text.AlignHCenter
                        verticalAlignment: Text.AlignVCenter
                    }
                }

                Button {
                    id: menuButton
                    objectName: "menuButton"
                    Layout.preferredWidth: Math.max(26, Math.round(chatSearchField.implicitHeight))
                    Layout.preferredHeight: Math.max(26, Math.round(chatSearchField.implicitHeight))
                    Layout.alignment: Qt.AlignVCenter
                    padding: 0
                    flat: true
                    text: "☰"
                    Accessible.name: qsTr("Menu")
                    ToolTip.visible: hovered && !pressed && !root.menuOpen
                    ToolTip.delay: 400
                    ToolTip.text: qsTr("Menu")
                    onClicked: root.openMenuRequested(menuButton)

                    background: Rectangle {
                        radius: 6
                        color: menuButton.hovered
                               ? Qt.alpha(root.palette.text, 0.08)
                               : "transparent"
                    }

                    contentItem: Label {
                        text: menuButton.text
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
                color: Qt.alpha(root.palette.text, 0.12)
            }
        }

        Rectangle {
            id: searchStatusBar
            visible: root.showSearchStatus
            Layout.fillWidth: true
            implicitHeight: visible ? searchStatusRow.implicitHeight + 8 : 0
            color: root.palette.window

            RowLayout {
                id: searchStatusRow
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                anchors.leftMargin: 10
                anchors.rightMargin: 10
                spacing: 6

                BusyIndicator {
                    running: root.bridge.search.searching
                    visible: running
                    implicitWidth: 16
                    implicitHeight: 16
                    Layout.alignment: Qt.AlignVCenter
                }

                Label {
                    id: searchStatusLabel
                    objectName: "searchStatusLabel"
                    Layout.fillWidth: true
                    Layout.minimumWidth: 0
                    wrapMode: Text.Wrap
                    font.pointSize: Math.max(8, chatSearchField.font.pointSize * 0.85)
                    color: root.bridge.search.errorText !== "" && !root.bridge.search.searching
                           ? "#c44536"
                           : Qt.alpha(root.palette.windowText, 0.72)
                    text: {
                        if (root.bridge.search.searching) {
                            return qsTr("Searching…")
                        }
                        if (root.bridge.search.unsupported) {
                            return qsTr("Message history search is not supported by this version of imsg")
                        }
                        if (root.bridge.search.errorText !== "") {
                            return root.bridge.search.errorText
                        }
                        if (root.searchActive && searchResultsView.count === 0) {
                            return qsTr("No matches")
                        }
                        return ""
                    }
                }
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
            id: searchResultsView
            objectName: "searchResultsView"
            visible: root.searchActive
            Layout.fillWidth: true
            Layout.fillHeight: true
            clip: true
            model: root.bridge.search
            boundsBehavior: Flickable.StopAtBounds
            highlightFollowsCurrentItem: false
            flickDeceleration: 800
            maximumFlickVelocity: 5000

            SmoothWheelHandler {
                flickable: searchResultsView
            }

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

            Keys.onPressed: (event) => root.handleSearchNavigationKey(event)

            section.property: "section"
            section.criteria: ViewSection.FullString
            section.delegate: Rectangle {
                id: sectionDelegate
                required property string section

                width: searchResultsView.width
                height: sectionLabel.implicitHeight + 10
                color: root.darkTheme
                       ? Qt.rgba(1, 1, 1, 0.04)
                       : Qt.rgba(0, 0, 0, 0.03)

                Label {
                    id: sectionLabel
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    anchors.leftMargin: 10
                    anchors.rightMargin: 10
                    text: sectionDelegate.section
                    font.bold: true
                    font.pointSize: Math.max(8, chatSearchField.font.pointSize * 0.85)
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

            delegate: ItemDelegate {
                id: searchRowDelegate
                objectName: "searchResultRow_" + index

                required property int index
                required property string rowKind
                required property string section
                required property double chatId
                required property string chatTitle
                required property double messageId
                required property string sender
                required property bool fromMe
                required property string snippet
                required property string timeText
                required property double at
                required property bool unread

                readonly property bool isSelected: ListView.isCurrentItem
                readonly property bool isMessage: rowKind === "message"
                readonly property string senderPrefix: fromMe
                                                       ? qsTr("You: ")
                                                       : (sender !== "" ? sender + ": " : "")

                width: searchResultsView.width
                implicitHeight: rowColumn.implicitHeight + 12
                leftPadding: 14
                rightPadding: 14
                topPadding: 6
                bottomPadding: 6
                focusPolicy: Qt.NoFocus
                highlighted: isSelected
                onClicked: root.activateSearchRow(searchRowDelegate.index)

                background: Item {
                    Rectangle {
                        anchors.fill: parent
                        anchors.leftMargin: 6
                        anchors.rightMargin: 6
                        anchors.topMargin: 2
                        anchors.bottomMargin: 2
                        radius: 8
                        color: searchRowDelegate.isSelected
                               ? root.accentColor
                               : (searchRowDelegate.hovered
                                  ? Qt.alpha(root.accentColor, 0.12)
                                  : "transparent")
                        border.width: !searchRowDelegate.isSelected && searchRowDelegate.hovered
                                      ? 1
                                      : 0
                        border.color: Qt.alpha(root.accentColor, 0.28)
                    }
                }

                contentItem: ColumnLayout {
                    id: rowColumn
                    spacing: 2

                    RowLayout {
                        Layout.fillWidth: true
                        spacing: 8

                        Item {
                            visible: !searchRowDelegate.isMessage
                            Layout.preferredWidth: 8
                            Layout.preferredHeight: 8
                            Layout.alignment: Qt.AlignVCenter

                            Rectangle {
                                anchors.fill: parent
                                radius: 4
                                visible: searchRowDelegate.unread
                                color: searchRowDelegate.isSelected
                                       ? root.accentTextColor
                                       : root.accentColor
                            }
                        }

                        Label {
                            id: rowTitleLabel
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                            text: searchRowDelegate.chatTitle
                            font.bold: searchRowDelegate.isMessage || searchRowDelegate.unread
                            elide: Text.ElideRight
                            color: searchRowDelegate.isSelected
                                   ? root.accentTextColor
                                   : root.palette.windowText
                        }

                        Label {
                            visible: searchRowDelegate.timeText !== ""
                            text: searchRowDelegate.timeText
                            font.pointSize: Math.max(8, rowTitleLabel.font.pointSize * 0.85)
                            color: searchRowDelegate.isSelected
                                   ? Qt.alpha(root.accentTextColor, 0.85)
                                   : Qt.alpha(root.palette.windowText, 0.6)
                        }
                    }

                    Label {
                        visible: searchRowDelegate.isMessage
                        Layout.fillWidth: true
                        Layout.minimumWidth: 0
                        text: searchRowDelegate.senderPrefix + searchRowDelegate.snippet
                        elide: Text.ElideRight
                        maximumLineCount: 1
                        font.pointSize: Math.max(8, rowTitleLabel.font.pointSize * 0.88)
                        color: searchRowDelegate.isSelected
                               ? Qt.alpha(root.accentTextColor, 0.88)
                               : Qt.alpha(root.palette.windowText, 0.68)
                    }
                }
            }
        }

        ListView {
            id: chatListView
            objectName: "chatListView"
            visible: !root.searchActive
            Layout.fillWidth: true
            Layout.fillHeight: true
            clip: true
            model: root.bridge.chats
            boundsBehavior: Flickable.StopAtBounds
            flickDeceleration: 800
            maximumFlickVelocity: 5000

            SmoothWheelHandler {
                flickable: chatListView
            }

            ScrollBar.vertical: ScrollBar {
                policy: ScrollBar.AsNeeded
            }

            onContentYChanged: root.reportVisibleChatRange()
            onHeightChanged: root.reportVisibleChatRange()
            onCountChanged: root.reportVisibleChatRange()
            onVisibleChanged: {
                if (visible) {
                    Qt.callLater(root.reportVisibleChatRange)
                }
            }
            Component.onCompleted: Qt.callLater(root.reportVisibleChatRange)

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
                required property string previewText
                required property string timeText
                required property bool unread
                required property string avatarInitials
                required property color avatarColor
                required property int index

                readonly property bool active: root.bridge.hasActiveChat
                                               && root.bridge.activeChatId === chatId

                width: chatListView.width
                height: root.chatRowHeight
                leftPadding: 12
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
                               ? root.accentColor
                               : (chatDelegate.hovered
                                  ? Qt.alpha(root.accentColor, 0.12)
                                  : "transparent")
                        border.width: !chatDelegate.active && chatDelegate.hovered ? 1 : 0
                        border.color: Qt.alpha(root.accentColor, 0.28)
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
                                   ? root.accentTextColor
                                   : root.accentColor
                        }
                    }

                    AvatarBadge {
                        initials: chatDelegate.avatarInitials
                        badgeColor: chatDelegate.avatarColor
                        size: 36
                        Layout.alignment: Qt.AlignVCenter
                    }

                    ColumnLayout {
                        Layout.fillWidth: true
                        Layout.minimumWidth: 0
                        Layout.alignment: Qt.AlignVCenter
                        spacing: 2

                        RowLayout {
                            Layout.fillWidth: true
                            spacing: 6

                            Label {
                                id: chatTitleLabel
                                objectName: "chatTitleLabel"
                                text: chatDelegate.title
                                font.bold: true
                                elide: Text.ElideRight
                                color: chatDelegate.active
                                       ? root.accentTextColor
                                       : root.palette.windowText
                                Layout.fillWidth: true
                                Layout.minimumWidth: 0
                            }

                            Label {
                                id: chatTimeLabel
                                objectName: "chatTimeLabel"
                                text: chatDelegate.timeText
                                font.pointSize: Math.max(8, chatTitleLabel.font.pointSize * 0.85)
                                color: chatDelegate.active
                                       ? Qt.alpha(root.accentTextColor, 0.85)
                                       : Qt.alpha(root.palette.windowText, 0.6)
                                Layout.alignment: Qt.AlignVCenter
                            }
                        }

                        Label {
                            id: chatPreviewLabel
                            objectName: "chatPreviewLabel"
                            text: chatDelegate.previewText
                            maximumLineCount: 1
                            elide: Text.ElideRight
                            font.pointSize: Math.max(8, chatTitleLabel.font.pointSize * 0.88)
                            color: chatDelegate.active
                                   ? Qt.alpha(root.accentTextColor, 0.85)
                                   : Qt.alpha(root.palette.windowText, 0.65)
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                        }
                    }
                }
            }
        }
    }
}
