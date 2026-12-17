pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls

Rectangle {
    id: root

    required property string initials
    required property color badgeColor
    property int size: 36

    implicitWidth: root.size
    implicitHeight: root.size
    width: root.size
    height: root.size
    radius: root.size / 2
    color: root.badgeColor

    Label {
        anchors.centerIn: parent
        text: root.initials
        color: "#FFFFFF"
        font.bold: true
        font.pixelSize: Math.max(10, Math.round(root.size * 0.4))
        horizontalAlignment: Text.AlignHCenter
        verticalAlignment: Text.AlignVCenter
    }
}
