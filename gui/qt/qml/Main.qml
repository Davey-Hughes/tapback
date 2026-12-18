pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

ApplicationWindow {
    id: root

    required property SessionBridge bridge
    required property WindowSettings settings

    // Start hidden so WindowSettings::show() restores size and screen placement before exposing.
    visible: false
    minimumWidth: 640
    minimumHeight: 440
    title: (bridge.hasActiveChat || bridge.isDirect) && bridge.activeTitle !== ""
           ? bridge.activeTitle + " — Tapback"
           : qsTr("Tapback")
    font.pointSize: settings.windowTextSize

    readonly property bool darkTheme: root.palette.window.hslLightness < 0.5
    readonly property color accentColor: root.settings.useImessageBlue
                                         ? (root.darkTheme ? "#0A84FF" : "#007AFF")
                                         : root.palette.highlight
    readonly property color accentTextColor: root.settings.useImessageBlue
                                             ? "#FFFFFF"
                                             : root.palette.highlightedText

    readonly property bool modalDialogOpen: newChatDialog.opened
                                          || shortcutsDialog.opened
                                          || fatalErrorDialog.opened

    readonly property bool showStatusBar: !root.bridge.linkConnected
                                        || root.bridge.canReconnect
                                        || root.bridge.contactsLoading
                                        || root.bridge.noticeText !== ""
                                        || root.bridge.activityText !== ""

    function syncFatalDialog(): void {
        if (root.bridge.fatalError !== "" && !fatalErrorDialog.opened) {
            fatalErrorDialog.open()
        }
    }

    onActiveChanged: root.bridge.windowActive = root.active
    onClosing: (close) => {
        close.accepted = false
        root.bridge.quit()
    }

    Component.onCompleted: {
        root.bridge.windowActive = root.active
        root.settings.show(root)
        root.syncFatalDialog()
    }

    Connections {
        target: root.bridge

        function onFatalErrorChanged(): void {
            root.syncFatalDialog()
        }

        function onKnownContactsOnlyChanged(): void {
            knownContactsAction.checked = root.bridge.knownContactsOnly
        }
    }

    Connections {
        target: root.settings

        function onSidebarWidthChanged(): void {
            chatListPane.SplitView.preferredWidth = root.settings.sidebarWidth
        }

        function onUseImessageBlueChanged(): void {
            imessageBlueAction.checked = root.settings.useImessageBlue
        }
    }

    Action {
        id: newChatAction
        objectName: "newChatAction"
        text: qsTr("New Chat")
        shortcut: "Ctrl+T"
        enabled: !root.modalDialogOpen
        onTriggered: newChatDialog.openNewChat()
    }

    Action {
        id: attachFileAction
        objectName: "attachFileAction"
        text: qsTr("Attach File")
        shortcut: "Ctrl+O"
        enabled: !root.modalDialogOpen
                 && !root.bridge.threadOpen
                 && (root.bridge.hasActiveChat || root.bridge.isDirect)
                 && root.bridge.canSend
                 && !root.bridge.readOnly
        onTriggered: conversationPane.openAttachDialog()
    }

    Action {
        id: reconnectAction
        objectName: "reconnectAction"
        text: qsTr("Reconnect")
        shortcut: "Ctrl+R"
        enabled: root.bridge.canReconnect && !fatalErrorDialog.opened
        onTriggered: root.bridge.reconnect()
    }

    Action {
        id: quitAction
        objectName: "quitAction"
        text: qsTr("Quit")
        shortcut: "Ctrl+Q"
        onTriggered: root.bridge.quit()
    }

    Action {
        id: findAction
        objectName: "findAction"
        text: qsTr("Find")
        shortcut: "Ctrl+F"
        enabled: !root.modalDialogOpen
        onTriggered: chatListPane.focusSearch()
    }

    Action {
        id: findNextAction
        objectName: "findNextAction"
        text: qsTr("Find Next")
        shortcut: "F3"
        enabled: !root.modalDialogOpen
                 && !root.bridge.threadOpen
                 && (root.bridge.hasActiveChat || root.bridge.isDirect)
                 && root.bridge.activeSearchQuery !== ""
                 && root.bridge.searchMatchCount > 0
        onTriggered: root.bridge.stepSearchMatch(true)
    }

    Action {
        id: findPrevAction
        objectName: "findPrevAction"
        text: qsTr("Find Previous")
        shortcut: "Shift+F3"
        enabled: !root.modalDialogOpen
                 && !root.bridge.threadOpen
                 && (root.bridge.hasActiveChat || root.bridge.isDirect)
                 && root.bridge.activeSearchQuery !== ""
                 && root.bridge.searchMatchCount > 0
        onTriggered: root.bridge.stepSearchMatch(false)
    }

    Action {
        id: clearSearchAction
        objectName: "clearSearchAction"
        text: qsTr("Clear Search Highlights")
        enabled: root.bridge.activeSearchQuery !== ""
        onTriggered: root.bridge.clearSearchHighlight()
    }

    Action {
        id: knownContactsAction
        objectName: "knownContactsAction"
        text: qsTr("Known Contacts Only")
        checkable: true
        checked: root.bridge.knownContactsOnly
        onTriggered: root.bridge.setKnownContactsOnly(knownContactsAction.checked)
    }

    Action {
        id: imessageBlueAction
        objectName: "imessageBlueAction"
        text: qsTr("Use iMessage Blue")
        checkable: true
        checked: root.settings.useImessageBlue
        onTriggered: root.settings.setUseImessageBlue(imessageBlueAction.checked)
    }

    Action {
        id: zoomInAction
        objectName: "zoomInAction"
        text: qsTr("Zoom In")
        shortcut: "Ctrl+="
        enabled: root.settings.windowTextSize < 24
        onTriggered: root.settings.setWindowTextSize(root.settings.windowTextSize + 1)
    }

    Action {
        id: zoomOutAction
        objectName: "zoomOutAction"
        text: qsTr("Zoom Out")
        shortcut: "Ctrl+-"
        enabled: root.settings.windowTextSize > 8
        onTriggered: root.settings.setWindowTextSize(root.settings.windowTextSize - 1)
    }

    Action {
        id: resetZoomAction
        objectName: "resetZoomAction"
        text: qsTr("Reset Zoom")
        shortcut: "Ctrl+0"
        onTriggered: root.settings.resetWindowTextSize()
    }

    Action {
        id: jumpToLatestAction
        objectName: "jumpToLatestAction"
        text: qsTr("Jump to Latest")
        enabled: !root.modalDialogOpen
                 && !root.bridge.threadOpen
                 && root.bridge.hasActiveChat
                 && !root.bridge.isDirect
                 && root.bridge.hasNewer
        onTriggered: {
            conversationPane.stickToBottom = true
            conversationPane.pendingBottomScroll = true
            root.bridge.jumpToLatest()
        }
    }

    Action {
        id: closeDirectAction
        objectName: "closeDirectAction"
        text: qsTr("Close Direct Chat")
        enabled: !root.modalDialogOpen && root.bridge.isDirect
        onTriggered: root.bridge.closeDirectChat()
    }

    Action {
        id: shortcutsAction
        objectName: "shortcutsAction"
        text: qsTr("Keyboard Shortcuts")
        shortcut: "F1"
        enabled: !root.modalDialogOpen
        onTriggered: shortcutsDialog.open()
    }

    // Secondary aliases only; primary sequences live on the Action objects above.
    Shortcut {
        id: findAliasShortcut
        sequence: "Ctrl+K"
        enabled: findAction.enabled
        onActivated: findAction.trigger()
    }

    Shortcut {
        id: newChatAliasShortcut
        sequence: "Ctrl+N"
        enabled: newChatAction.enabled && !chatListPane.searchFocused
        onActivated: newChatAction.trigger()
    }

    Shortcut {
        id: zoomInAliasShortcut
        sequence: "Ctrl++"
        enabled: zoomInAction.enabled
        onActivated: zoomInAction.trigger()
    }

    Shortcut {
        id: clearSearchShortcut
        sequence: "Esc"
        enabled: !root.modalDialogOpen
                 && !root.bridge.threadOpen
                 && !(chatListPane.searchFocused && chatListPane.hasSearchText)
                 && root.bridge.activeSearchQuery !== ""
        onActivated: root.bridge.clearSearchHighlight()
    }

    TextMetrics {
        id: shortcutsLabelMetrics
        font: overflowMenu.font
        text: qsTr("Keyboard Shortcuts")
    }

    TextMetrics {
        id: shortcutKeyMetrics
        font: overflowMenu.font
        text: qsTr("Ctrl+0")
    }

    TextMetrics {
        id: knownContactsMetrics
        font: overflowMenu.font
        text: qsTr("Known Contacts Only")
    }

    Menu {
        id: overflowMenu
        objectName: "overflowMenu"
        font.pointSize: root.settings.windowTextSize
        width: Math.max(
            260,
            Math.ceil(
                Math.max(
                    shortcutsLabelMetrics.advanceWidth + shortcutKeyMetrics.advanceWidth,
                    knownContactsMetrics.advanceWidth
                ) + 104
            )
        )

        MenuItem {
            objectName: "newChatMenuItem"
            action: newChatAction
        }
        MenuItem {
            objectName: "attachFileMenuItem"
            action: attachFileAction
        }
        MenuSeparator {}
        MenuItem {
            objectName: "knownContactsMenuItem"
            action: knownContactsAction
        }
        MenuItem {
            objectName: "imessageBlueMenuItem"
            action: imessageBlueAction
        }
        MenuSeparator {}
        MenuItem {
            objectName: "zoomInMenuItem"
            action: zoomInAction
        }
        MenuItem {
            objectName: "zoomOutMenuItem"
            action: zoomOutAction
        }
        MenuItem {
            objectName: "resetZoomMenuItem"
            action: resetZoomAction
        }
        MenuSeparator {}
        MenuItem {
            objectName: "jumpToLatestMenuItem"
            action: jumpToLatestAction
        }
        MenuItem {
            objectName: "closeDirectMenuItem"
            action: closeDirectAction
        }
        MenuItem {
            objectName: "reconnectMenuItem"
            action: reconnectAction
        }
        MenuSeparator {}
        MenuItem {
            objectName: "shortcutsMenuItem"
            action: shortcutsAction
        }
        MenuItem {
            objectName: "quitMenuItem"
            action: quitAction
        }
    }

    SplitView {
        id: mainSplit
        objectName: "mainSplitView"
        anchors.fill: parent
        orientation: Qt.Horizontal

        handle: Item {
            id: splitHandle
            implicitWidth: 5
            implicitHeight: 5

            Rectangle {
                anchors.top: parent.top
                anchors.bottom: parent.bottom
                anchors.horizontalCenter: parent.horizontalCenter
                width: 1
                color: splitHandle.SplitHandle.hovered || splitHandle.SplitHandle.pressed
                       ? root.accentColor
                       : Qt.alpha(root.palette.text, 0.14)
            }
        }

        onResizingChanged: {
            if (!resizing && chatListPane.width > 0) {
                root.settings.setSidebarWidth(Math.round(chatListPane.width))
            }
        }

        ChatListPane {
            id: chatListPane
            objectName: "chatListPane"
            bridge: root.bridge
            darkTheme: root.darkTheme
            accentColor: root.accentColor
            accentTextColor: root.accentTextColor
            menuOpen: overflowMenu.visible
            SplitView.minimumWidth: 180
            SplitView.maximumWidth: 520
            SplitView.preferredWidth: root.settings.sidebarWidth
            onOpenNewChatRequested: newChatDialog.openNewChat()
            onOpenMenuRequested: (anchor) => overflowMenu.popup(anchor, 0, anchor.height)
        }

        ConversationPane {
            id: conversationPane
            objectName: "conversationPane"
            bridge: root.bridge
            darkTheme: root.darkTheme
            accentColor: root.accentColor
            accentTextColor: root.accentTextColor
            modalDialogOpen: root.modalDialogOpen
            searchCapturingEsc: chatListPane.searchFocused && chatListPane.hasSearchText
            SplitView.fillWidth: true
            SplitView.minimumWidth: 360
        }
    }

    footer: Rectangle {
        id: statusBar
        objectName: "statusBar"
        visible: root.showStatusBar
        implicitHeight: visible ? Math.max(26, statusRow.implicitHeight + 8) : 0
        color: root.palette.window

        Rectangle {
            anchors.top: parent.top
            anchors.left: parent.left
            anchors.right: parent.right
            height: 1
            color: Qt.alpha(root.palette.text, 0.14)
        }

        RowLayout {
            id: statusRow
            objectName: "statusRow"
            anchors.fill: parent
            anchors.leftMargin: 12
            anchors.rightMargin: 12
            spacing: 8

            Rectangle {
                id: linkIndicator
                objectName: "linkIndicator"
                implicitWidth: 8
                implicitHeight: 8
                radius: 4
                color: root.bridge.linkConnected
                       ? root.accentColor
                       : (root.bridge.canReconnect
                          ? "#c44536"
                          : Qt.alpha(root.palette.text, 0.45))
                Layout.alignment: Qt.AlignVCenter
            }

            Label {
                id: statusTextLabel
                objectName: "statusTextLabel"
                text: root.bridge.statusText
                color: root.palette.windowText
                elide: Text.ElideRight
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                Layout.maximumWidth: implicitWidth
            }

            Label {
                id: contactsLoadingLabel
                objectName: "contactsLoadingLabel"
                visible: root.bridge.contactsLoading
                text: qsTr("Loading contacts…")
                color: Qt.alpha(root.palette.windowText, 0.7)
            }

            Button {
                id: reconnectButton
                objectName: "reconnectButton"
                visible: root.bridge.canReconnect
                text: qsTr("Reconnect")
                onClicked: root.bridge.reconnect()
            }

            Item {
                Layout.fillWidth: true
                Layout.minimumWidth: 0
            }

            Label {
                id: noticeTextLabel
                objectName: "noticeTextLabel"
                visible: text !== ""
                text: root.bridge.noticeText
                color: "#c44536"
                elide: Text.ElideRight
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                Layout.maximumWidth: Math.min(340, implicitWidth)
            }

            Label {
                id: activityTextLabel
                objectName: "activityTextLabel"
                visible: text !== ""
                text: root.bridge.activityText
                color: Qt.alpha(root.palette.windowText, 0.75)
                elide: Text.ElideRight
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                Layout.maximumWidth: Math.min(320, implicitWidth)
            }

            Button {
                id: dismissStatusButton
                objectName: "dismissStatusButton"
                visible: root.bridge.hasDismissibleStatus
                text: "×"
                flat: true
                padding: 0
                implicitWidth: Math.max(20, implicitContentWidth + 6)
                implicitHeight: Math.max(20, implicitContentHeight + 2)
                Layout.alignment: Qt.AlignVCenter
                Accessible.name: qsTr("Dismiss status")
                ToolTip.visible: hovered
                ToolTip.text: qsTr("Dismiss")
                onClicked: root.bridge.dismissTransientStatus()
            }
        }
    }

    NewChatDialog {
        id: newChatDialog
        bridge: root.bridge
    }

    ShortcutsDialog {
        id: shortcutsDialog
    }

    Dialog {
        id: fatalErrorDialog
        objectName: "fatalErrorDialog"
        title: qsTr("Tapback Cannot Start")
        modal: true
        anchors.centerIn: Overlay.overlay
        closePolicy: Popup.NoAutoClose
        standardButtons: Dialog.Close
        width: Math.min(460, Math.max(280, root.width - 48))

        onAccepted: root.bridge.quit()
        onRejected: root.bridge.quit()

        contentItem: Label {
            id: fatalErrorText
            objectName: "fatalErrorText"
            text: root.bridge.fatalError
            wrapMode: Text.Wrap
            color: root.palette.windowText
        }
    }
}
