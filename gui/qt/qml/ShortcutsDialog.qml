pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts

Dialog {
    id: root
    objectName: "shortcutsDialog"

    readonly property var shortcutSections: [
        {
            title: qsTr("Navigation & Search"),
            items: [
                { keys: "Ctrl+F / Ctrl+K", label: qsTr("Search chats and messages") },
                { keys: "F3", label: qsTr("Next search match") },
                { keys: "Shift+F3", label: qsTr("Previous search match") },
                { keys: "Esc", label: qsTr("Close open thread or clear search highlights") },
                { keys: "Ctrl+T / Ctrl+N", label: qsTr("Start a new chat") },
                { keys: "Up / Down, Ctrl+P / Ctrl+N", label: qsTr("Navigate inline search / dialog results") }
            ]
        },
        {
            title: qsTr("Composing & Attachments"),
            items: [
                { keys: "Enter", label: qsTr("Send message") },
                { keys: "Shift+Enter", label: qsTr("Insert newline") },
                { keys: "Ctrl+O", label: qsTr("Attach file") },
                { keys: "Ctrl+V", label: qsTr("Paste image from clipboard") }
            ]
        },
        {
            title: qsTr("View & Session"),
            items: [
                { keys: "Ctrl+= / Ctrl++", label: qsTr("Zoom in") },
                { keys: "Ctrl+-", label: qsTr("Zoom out") },
                { keys: "Ctrl+0", label: qsTr("Reset zoom") },
                { keys: "Ctrl+R", label: qsTr("Reconnect") },
                { keys: "Ctrl+Q", label: qsTr("Quit") },
                { keys: "F1", label: qsTr("Keyboard shortcuts") }
            ]
        }
    ]

    title: qsTr("Keyboard Shortcuts")
    modal: true
    focus: true
    anchors.centerIn: Overlay.overlay
    padding: 12
    standardButtons: Dialog.Close
    width: Math.min(540, Math.max(320, (parent ? parent.width : 588) - 48))
    height: Math.min(500, Math.max(300, (parent ? parent.height : 600) - 48))

    onOpened: root.forceActiveFocus()

    contentItem: ScrollView {
        id: scrollView
        clip: true
        contentWidth: availableWidth
        ScrollBar.horizontal.policy: ScrollBar.AlwaysOff

        ColumnLayout {
            width: scrollView.availableWidth
            spacing: 14

            Repeater {
                model: root.shortcutSections

                delegate: ColumnLayout {
                    id: sectionItem

                    required property var modelData
                    readonly property string sectionTitle: String(modelData.title ?? "")
                    readonly property var sectionRows: modelData.items ?? []

                    Layout.fillWidth: true
                    spacing: 6

                    Label {
                        id: sectionHeaderLabel
                        Layout.fillWidth: true
                        text: sectionItem.sectionTitle
                        font.bold: true
                        color: root.palette.windowText
                    }

                    Rectangle {
                        Layout.fillWidth: true
                        implicitHeight: 1
                        color: Qt.alpha(root.palette.text, 0.14)
                    }

                    Repeater {
                        model: sectionItem.sectionRows

                        delegate: RowLayout {
                            id: shortcutRow

                            required property var modelData
                            readonly property string keysText: String(modelData.keys ?? "")
                            readonly property string descText: String(modelData.label ?? "")

                            Layout.fillWidth: true
                            spacing: 12

                            Label {
                                Layout.fillWidth: true
                                Layout.minimumWidth: 0
                                text: shortcutRow.descText
                                wrapMode: Text.Wrap
                                color: root.palette.windowText
                            }

                            Rectangle {
                                radius: 5
                                color: root.palette.alternateBase
                                border.width: 1
                                border.color: Qt.alpha(root.palette.text, 0.2)
                                implicitWidth: keyBadgeLabel.implicitWidth + 12
                                implicitHeight: keyBadgeLabel.implicitHeight + 6
                                Layout.alignment: Qt.AlignRight | Qt.AlignVCenter

                                Label {
                                    id: keyBadgeLabel
                                    anchors.centerIn: parent
                                    text: shortcutRow.keysText
                                    font.pointSize: Math.max(8, sectionHeaderLabel.font.pointSize * 0.88)
                                    color: root.palette.windowText
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
