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
    }

    Connections {
        target: root.settings

        function onSidebarWidthChanged(): void {
            chatListPane.SplitView.preferredWidth = root.settings.sidebarWidth
        }
    }

    Shortcut {
        sequence: "Ctrl+R"
        enabled: root.bridge.canReconnect
        onActivated: root.bridge.reconnect()
    }

    Shortcut {
        sequence: "Ctrl+Q"
        onActivated: root.bridge.quit()
    }

    SplitView {
        id: mainSplit
        objectName: "mainSplitView"
        anchors.fill: parent
        orientation: Qt.Horizontal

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
        }

        ConversationPane {
            id: conversationPane
            objectName: "conversationPane"
            bridge: root.bridge
            SplitView.fillWidth: true
            SplitView.minimumWidth: 360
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
