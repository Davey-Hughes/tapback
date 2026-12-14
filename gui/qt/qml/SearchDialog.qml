pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

Dialog {
    id: root
    objectName: "searchDialog"

    required property SessionBridge bridge

    property bool acceptedSelection: false

    title: qsTr("Search Chats and Messages")
    modal: true
    focus: true
    anchors.centerIn: Overlay.overlay
    padding: 12
    standardButtons: Dialog.Cancel
    width: Math.min(540, Math.max(320, (parent ? parent.width : 588) - 48))
    height: Math.min(480, Math.max(300, (parent ? parent.height : 600) - 48))

    function openSearch(): void {
        root.acceptedSelection = false
        searchQueryField.text = ""
        root.bridge.setSearchQuery("")
        searchResultsView.currentIndex = searchResultsView.count > 0 ? 0 : -1
        searchResultsView.positionViewAtBeginning()
        root.open()
        searchQueryField.forceActiveFocus()
    }

    function moveSelection(delta: int): void {
        if (searchResultsView.count <= 0) {
            searchResultsView.currentIndex = -1
            return
        }
        const base = searchResultsView.currentIndex < 0 ? 0 : searchResultsView.currentIndex
        const next = Math.max(0, Math.min(searchResultsView.count - 1, base + delta))
        searchResultsView.currentIndex = next
        searchResultsView.positionViewAtIndex(next, ListView.Contain)
    }

    function acceptRow(row: int): void {
        if (row < 0 || row >= searchResultsView.count) {
            return
        }
        searchResultsView.currentIndex = row
        root.acceptedSelection = true
        root.bridge.openSearchRow(row)
        root.accept()
    }

    function confirmCurrentSelection(): void {
        if (searchResultsView.count > 0 && searchResultsView.currentIndex >= 0) {
            root.acceptRow(searchResultsView.currentIndex)
            return
        }
        if (searchQueryField.text.trim().length > 0) {
            root.bridge.submitSearchNow()
        }
    }

    function handleNavigationKey(event: KeyEvent): void {
        if (event.key === Qt.Key_Up
                || (event.key === Qt.Key_P && (event.modifiers & Qt.ControlModifier))) {
            event.accepted = true
            root.moveSelection(-1)
        } else if (event.key === Qt.Key_Down
                   || (event.key === Qt.Key_N && (event.modifiers & Qt.ControlModifier))) {
            event.accepted = true
            root.moveSelection(1)
        } else if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter) {
            event.accepted = true
            root.confirmCurrentSelection()
        }
    }

    onAboutToShow: root.acceptedSelection = false
    onOpened: searchQueryField.forceActiveFocus()

    // Cancel only when dismissed without accepting so openSearchRow() reads target/query first.
    onRejected: {
        if (!root.acceptedSelection) {
            root.bridge.cancelSearch()
        }
    }

    onClosed: {
        if (!root.acceptedSelection) {
            root.bridge.cancelSearch()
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

    contentItem: ColumnLayout {
        spacing: 10

        TextField {
            id: searchQueryField
            objectName: "searchQueryField"
            Layout.fillWidth: true
            Layout.minimumHeight: clearSearchQueryButton.height
            placeholderText: qsTr("Search chats or messages…")
            selectByMouse: true
            rightPadding: clearSearchQueryButton.visible ? clearSearchQueryButton.width + 10 : 8

            onTextChanged: {
                root.bridge.setSearchQuery(text)
                searchResultsView.currentIndex = searchResultsView.count > 0 ? 0 : -1
            }

            Keys.onPressed: (event) => root.handleNavigationKey(event)

            Button {
                id: clearSearchQueryButton
                objectName: "clearSearchQueryButton"
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                anchors.rightMargin: 4
                width: Math.max(22, implicitHeight)
                height: Math.max(22, implicitHeight)
                padding: 0
                flat: true
                text: "×"
                visible: searchQueryField.text.length > 0
                Accessible.name: qsTr("Clear search query")
                onClicked: {
                    searchQueryField.text = ""
                    searchQueryField.forceActiveFocus()
                }
            }
        }

        RowLayout {
            Layout.fillWidth: true
            spacing: 6

            BusyIndicator {
                running: root.bridge.search.searching
                visible: running
                implicitWidth: 16
                implicitHeight: 16
            }

            Label {
                id: searchStatusLabel
                objectName: "searchStatusLabel"
                Layout.fillWidth: true
                Layout.minimumWidth: 0
                wrapMode: Text.Wrap
                font.pointSize: Math.max(8, searchQueryField.font.pointSize * 0.88)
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
                    if (searchQueryField.text.trim().length > 0 && searchResultsView.count === 0) {
                        return qsTr("No matches")
                    }
                    return qsTr("Type to filter chats or search message history")
                }
            }
        }

        Rectangle {
            Layout.fillWidth: true
            Layout.fillHeight: true
            radius: 6
            color: root.palette.base
            border.width: 1
            border.color: Qt.alpha(root.palette.text, 0.14)

            ListView {
                id: searchResultsView
                objectName: "searchResultsView"
                anchors.fill: parent
                anchors.margins: 1
                clip: true
                model: root.bridge.search
                boundsBehavior: Flickable.StopAtBounds
                highlightFollowsCurrentItem: false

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

                Keys.onPressed: (event) => root.handleNavigationKey(event)

                section.property: "section"
                section.criteria: ViewSection.FullString
                section.delegate: Rectangle {
                    id: sectionDelegate
                    required property string section

                    width: searchResultsView.width
                    height: sectionLabel.implicitHeight + 10
                    color: root.palette.alternateBase

                    Label {
                        id: sectionLabel
                        anchors.left: parent.left
                        anchors.right: parent.right
                        anchors.verticalCenter: parent.verticalCenter
                        anchors.leftMargin: 10
                        anchors.rightMargin: 10
                        text: sectionDelegate.section
                        font.bold: true
                        font.pointSize: Math.max(8, searchQueryField.font.pointSize * 0.85)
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
                    required property bool isGroup

                    readonly property bool isSelected: ListView.isCurrentItem
                    readonly property bool isMessage: rowKind === "message"
                    readonly property string senderPrefix: fromMe
                                                           ? qsTr("You: ")
                                                           : (sender !== "" ? sender + ": " : "")

                    width: searchResultsView.width
                    implicitHeight: rowColumn.implicitHeight + 12
                    leftPadding: 12
                    rightPadding: 12
                    topPadding: 6
                    bottomPadding: 6
                    highlighted: isSelected
                    onClicked: root.acceptRow(searchRowDelegate.index)

                    background: Item {
                        Rectangle {
                            anchors.fill: parent
                            anchors.leftMargin: 4
                            anchors.rightMargin: 4
                            anchors.topMargin: 2
                            anchors.bottomMargin: 2
                            radius: 6
                            color: searchRowDelegate.isSelected
                                   ? root.palette.highlight
                                   : (searchRowDelegate.hovered
                                      ? Qt.alpha(root.palette.highlight, 0.14)
                                      : "transparent")
                            border.width: !searchRowDelegate.isSelected && searchRowDelegate.hovered
                                          ? 1
                                          : 0
                            border.color: Qt.alpha(root.palette.highlight, 0.28)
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
                                           ? root.palette.highlightedText
                                           : root.palette.highlight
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
                                       ? root.palette.highlightedText
                                       : root.palette.text
                            }

                            Rectangle {
                                visible: !searchRowDelegate.isMessage && searchRowDelegate.isGroup
                                radius: 4
                                color: searchRowDelegate.isSelected
                                       ? Qt.alpha(root.palette.highlightedText, 0.2)
                                       : Qt.alpha(root.palette.text, 0.08)
                                implicitWidth: searchGroupTagLabel.implicitWidth + 10
                                implicitHeight: searchGroupTagLabel.implicitHeight + 4
                                Layout.alignment: Qt.AlignVCenter

                                Label {
                                    id: searchGroupTagLabel
                                    anchors.centerIn: parent
                                    text: qsTr("Group")
                                    font.pointSize: Math.max(8, rowTitleLabel.font.pointSize * 0.82)
                                    color: searchRowDelegate.isSelected
                                           ? root.palette.highlightedText
                                           : Qt.alpha(root.palette.text, 0.72)
                                }
                            }

                            Label {
                                visible: searchRowDelegate.timeText !== ""
                                text: searchRowDelegate.timeText
                                font.pointSize: Math.max(8, rowTitleLabel.font.pointSize * 0.85)
                                opacity: searchRowDelegate.isSelected ? 0.9 : 0.68
                                color: searchRowDelegate.isSelected
                                       ? root.palette.highlightedText
                                       : root.palette.text
                            }
                        }

                        Label {
                            visible: searchRowDelegate.isMessage
                            Layout.fillWidth: true
                            Layout.minimumWidth: 0
                            text: searchRowDelegate.senderPrefix + searchRowDelegate.snippet
                            elide: Text.ElideRight
                            maximumLineCount: 1
                            font.pointSize: Math.max(8, rowTitleLabel.font.pointSize * 0.9)
                            color: searchRowDelegate.isSelected
                                   ? root.palette.highlightedText
                                   : Qt.alpha(root.palette.text, 0.78)
                        }
                    }
                }
            }
        }
    }
}
