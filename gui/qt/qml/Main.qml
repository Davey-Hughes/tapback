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

    readonly property bool modalDialogOpen: searchDialog.opened
                                          || newChatDialog.opened
                                          || shortcutsDialog.opened
                                          || fatalErrorDialog.opened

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
        onTriggered: searchDialog.openSearch()
    }

    Action {
        id: findNextAction
        objectName: "findNextAction"
        text: qsTr("Find Next")
        shortcut: "F3"
        enabled: !root.modalDialogOpen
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
        enabled: newChatAction.enabled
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
        enabled: !root.modalDialogOpen && root.bridge.activeSearchQuery !== ""
        onActivated: root.bridge.clearSearchHighlight()
    }

    menuBar: MenuBar {
        id: mainMenuBar
        objectName: "mainMenuBar"

        Menu {
            id: fileMenu
            objectName: "fileMenu"
            title: qsTr("File")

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
                objectName: "reconnectMenuItem"
                action: reconnectAction
            }
            MenuSeparator {}
            MenuItem {
                objectName: "quitMenuItem"
                action: quitAction
            }
        }

        Menu {
            id: editMenu
            objectName: "editMenu"
            title: qsTr("Edit")

            MenuItem {
                objectName: "findMenuItem"
                action: findAction
            }
            MenuItem {
                objectName: "findNextMenuItem"
                action: findNextAction
            }
            MenuItem {
                objectName: "findPrevMenuItem"
                action: findPrevAction
            }
            MenuSeparator {}
            MenuItem {
                objectName: "clearSearchMenuItem"
                action: clearSearchAction
            }
        }

        Menu {
            id: viewMenu
            objectName: "viewMenu"
            title: qsTr("View")

            MenuItem {
                objectName: "knownContactsMenuItem"
                action: knownContactsAction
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
        }

        Menu {
            id: chatMenu
            objectName: "chatMenu"
            title: qsTr("Chat")

            MenuItem {
                objectName: "jumpToLatestMenuItem"
                action: jumpToLatestAction
            }
            MenuItem {
                objectName: "closeDirectMenuItem"
                action: closeDirectAction
            }
        }

        Menu {
            id: helpMenu
            objectName: "helpMenu"
            title: qsTr("Help")

            MenuItem {
                objectName: "shortcutsMenuItem"
                action: shortcutsAction
            }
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
                       ? root.palette.highlight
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
            SplitView.minimumWidth: 180
            SplitView.maximumWidth: 520
            SplitView.preferredWidth: root.settings.sidebarWidth
            onOpenSearchRequested: searchDialog.openSearch()
            onOpenNewChatRequested: newChatDialog.openNewChat()
        }

        ConversationPane {
            id: conversationPane
            objectName: "conversationPane"
            bridge: root.bridge
            SplitView.fillWidth: true
            SplitView.minimumWidth: 360
            onOpenSearchRequested: searchDialog.openSearch()
        }
    }

    footer: Rectangle {
        id: statusBar
        objectName: "statusBar"
        implicitHeight: Math.max(28, statusRow.implicitHeight + 10)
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
                       ? root.palette.highlight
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
        }
    }

    SearchDialog {
        id: searchDialog
        bridge: root.bridge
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
