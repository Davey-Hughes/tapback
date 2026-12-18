pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Tapback 1.0

Item {
    id: root
    objectName: "messageBubble_" + (isLocal ? "local_" : "row_") + Math.trunc(messageId)

    required property SessionBridge bridge
    required property real listWidth
    required property color accentColor
    required property color accentTextColor
    required property bool darkTheme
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

    readonly property real maxBubbleWidth: Math.max(180, (root.listWidth - 32) * 0.72)
    readonly property real maxContentWidth: Math.max(156, maxBubbleWidth - 24)
    readonly property string bodyDisplayText: {
        if (root.isUnsent || root.isUnsupported) {
            return root.bodyText
        }
        if (root.edited && root.bodyText !== "") {
            return root.bodyText + " (edited)"
        }
        return root.bodyText
    }
    readonly property bool isStandalonePhoto: {
        if (root.bodyDisplayText !== "" || root.showReplyQuote
                || !root.attachments || root.attachments.length !== 1) {
            return false
        }
        const firstAtt = root.attachments[0]
        return String(firstAtt.kind ?? "") === "photo"
               && String(firstAtt.previewState ?? "") === "ready"
    }
    readonly property Item activeBubbleItem: root.isStandalonePhoto
                                             ? standalonePhotoCard
                                             : bubbleRect
    readonly property color bubbleBackgroundColor: {
        if (root.fromMe) {
            return root.sendFailed
                   ? Qt.alpha("#c44536", 0.16)
                   : root.accentColor
        }
        return root.darkTheme
               ? Qt.rgba(1, 1, 1, 0.11)
               : Qt.rgba(0, 0, 0, 0.065)
    }
    readonly property color bubbleBorderColor: {
        if (root.isCurrentSearchMatch) {
            return root.fromMe && !root.sendFailed
                   ? root.accentTextColor
                   : root.accentColor
        }
        if (root.isSearchMatch) {
            return root.fromMe && !root.sendFailed
                   ? Qt.alpha(root.accentTextColor, 0.75)
                   : Qt.alpha(root.accentColor, 0.72)
        }
        if (root.fromMe && root.sendFailed) {
            return "#c44536"
        }
        return "transparent"
    }
    readonly property color bubbleTextColor: {
        if (root.fromMe && !root.sendFailed) {
            return root.accentTextColor
        }
        return root.palette.text
    }

    width: root.listWidth
    implicitHeight: outerColumn.implicitHeight + outerColumn.anchors.topMargin
                    + (root.isGroupEnd ? 2 : 1)

    Rectangle {
        id: searchRowBackdrop
        anchors.fill: parent
        anchors.leftMargin: 6
        anchors.rightMargin: 6
        anchors.topMargin: 1
        anchors.bottomMargin: 1
        radius: 10
        visible: root.isCurrentSearchMatch
        color: Qt.alpha(root.accentColor, 0.14)
    }

    ColumnLayout {
        id: outerColumn
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: parent.top
        anchors.leftMargin: 16
        anchors.rightMargin: 16
        anchors.topMargin: root.showTimeHeader ? 10 : (root.isGroupStart ? 6 : 1)
        spacing: 2

        Label {
            id: timeHeaderLabel
            objectName: "timeHeaderLabel"
            visible: root.showTimeHeader
            text: root.timeHeaderText
            Layout.fillWidth: true
            Layout.topMargin: 2
            Layout.bottomMargin: 4
            horizontalAlignment: Text.AlignHCenter
            font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.85)
            color: Qt.alpha(root.palette.text, 0.55)
        }

        Label {
            id: senderLabel
            objectName: "senderLabel"
            visible: root.showSender
            text: root.sender
            font.bold: true
            font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.9)
            color: Qt.alpha(root.palette.text, 0.78)
            Layout.leftMargin: 12
            Layout.topMargin: 2
            Layout.alignment: Qt.AlignLeft
        }

        Item {
            id: bubbleContainer
            Layout.fillWidth: true
            Layout.topMargin: root.reactions.length > 0 ? 10 : 0
            implicitHeight: Math.max(root.activeBubbleItem.implicitHeight,
                                     reactionsFlow.visible
                                         ? Math.max(0, reactionsFlow.height - 10)
                                         : 0)

            Canvas {
                id: bubbleTail
                objectName: "bubbleTail"
                readonly property real tailWidth: 6
                readonly property real cornerRadius: Math.min(
                    17, bubbleRect.width / 2, bubbleRect.height / 2)

                // Hide the tail when a border is drawn so the outline does not cut across its base.
                visible: root.isGroupEnd && !root.isStandalonePhoto && bubbleRect.border.width <= 0
                z: 0
                width: cornerRadius + tailWidth
                height: cornerRadius
                anchors.bottom: bubbleRect.bottom
                anchors.right: root.fromMe ? bubbleRect.right : undefined
                anchors.rightMargin: root.fromMe ? -tailWidth : 0
                anchors.left: root.fromMe ? undefined : bubbleRect.left
                anchors.leftMargin: root.fromMe ? 0 : -tailWidth

                onWidthChanged: requestPaint()
                onHeightChanged: requestPaint()
                onVisibleChanged: {
                    if (visible) {
                        requestPaint()
                    }
                }
                Component.onCompleted: requestPaint()

                Connections {
                    target: root

                    function onBubbleBackgroundColorChanged(): void {
                        bubbleTail.requestPaint()
                    }

                    function onFromMeChanged(): void {
                        bubbleTail.requestPaint()
                    }
                }

                onPaint: {
                    const ctx = getContext("2d")
                    ctx.reset()
                    if (width <= 0 || height <= 0) {
                        return
                    }
                    const r = cornerRadius
                    // Overlap opaque fills slightly so anti-aliasing leaves no hairline gap;
                    // meet translucent fills along the arc to avoid double-alpha seams.
                    const arcR = root.bubbleBackgroundColor.a >= 0.99
                                 ? Math.max(0, r - 1.5)
                                 : r
                    ctx.save()
                    if (!root.fromMe) {
                        ctx.translate(width, 0)
                        ctx.scale(-1, 1)
                    }
                    ctx.beginPath()
                    ctx.moveTo(r, 0)
                    ctx.quadraticCurveTo(r, r * 0.72, r + tailWidth - 0.5, r - 0.5)
                    ctx.quadraticCurveTo(r * 0.9, r, 0, r)
                    ctx.arc(0, 0, arcR, Math.PI / 2, 0, true)
                    ctx.closePath()
                    ctx.fillStyle = root.bubbleBackgroundColor
                    ctx.fill()
                    ctx.restore()
                }
            }

            Rectangle {
                id: bubbleRect
                objectName: "bubbleRect"
                visible: !root.isStandalonePhoto
                z: 1
                anchors.top: parent.top
                anchors.right: root.fromMe ? parent.right : undefined
                anchors.left: root.fromMe ? undefined : parent.left
                implicitWidth: Math.min(root.maxBubbleWidth, Math.max(36, bubbleColumn.implicitWidth + 24))
                implicitHeight: bubbleColumn.implicitHeight + 16
                topLeftRadius: root.fromMe ? 17 : (root.isGroupStart ? 17 : 5)
                topRightRadius: root.fromMe ? (root.isGroupStart ? 17 : 5) : 17
                bottomLeftRadius: root.fromMe ? 17 : (root.isGroupEnd ? 17 : 5)
                bottomRightRadius: root.fromMe ? (root.isGroupEnd ? 17 : 5) : 17
                color: root.bubbleBackgroundColor
                border.color: root.bubbleBorderColor
                border.width: root.isCurrentSearchMatch
                              ? 2.5
                              : (root.isSearchMatch
                                 ? 1.5
                                 : (root.fromMe && root.sendFailed ? 1 : 0))

                // Keep search highlights visible on outgoing bubbles whose fill is already accentColor.
                Rectangle {
                    visible: root.fromMe && !root.sendFailed
                             && (root.isSearchMatch || root.isCurrentSearchMatch)
                    anchors.fill: parent
                    anchors.margins: -3
                    topLeftRadius: bubbleRect.topLeftRadius + 3
                    topRightRadius: bubbleRect.topRightRadius + 3
                    bottomLeftRadius: bubbleRect.bottomLeftRadius + 3
                    bottomRightRadius: bubbleRect.bottomRightRadius + 3
                    color: "transparent"
                    border.width: root.isCurrentSearchMatch ? 2 : 1.5
                    border.color: root.isCurrentSearchMatch
                                  ? root.accentColor
                                  : Qt.alpha(root.accentColor, 0.72)
                }

                ColumnLayout {
                    id: bubbleColumn
                    anchors.left: parent.left
                    anchors.top: parent.top
                    anchors.leftMargin: 12
                    anchors.topMargin: 8
                    spacing: 6

                    Rectangle {
                        id: replyStrip
                        objectName: "replyStrip"
                        visible: root.showReplyQuote
                        Layout.maximumWidth: root.maxContentWidth
                        implicitWidth: Math.min(root.maxContentWidth, replyRow.implicitWidth + 14)
                        implicitHeight: replyRow.implicitHeight + 8
                        radius: 6
                        color: root.fromMe && !root.sendFailed
                               ? Qt.alpha(root.accentTextColor, 0.15)
                               : Qt.alpha(root.palette.text, 0.07)

                        RowLayout {
                            id: replyRow
                            anchors.fill: parent
                            anchors.margins: 4
                            spacing: 6

                            Rectangle {
                                implicitWidth: 3
                                Layout.fillHeight: true
                                radius: 1.5
                                color: root.fromMe && !root.sendFailed
                                       ? Qt.alpha(root.accentTextColor, 0.75)
                                       : root.accentColor
                            }

                            Label {
                                id: replyQuoteLabel
                                objectName: "replyQuoteLabel"
                                text: root.replyText
                                elide: Text.ElideRight
                                font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.88)
                                color: root.bubbleTextColor
                                opacity: 0.88
                                Layout.maximumWidth: root.maxContentWidth - 20
                            }
                        }

                        MouseArea {
                            anchors.fill: parent
                            acceptedButtons: root.threadId !== "" ? Qt.LeftButton : Qt.NoButton
                            cursorShape: root.threadId !== "" ? Qt.PointingHandCursor : Qt.ArrowCursor
                            onClicked: {
                                if (root.threadId !== "") {
                                    root.bridge.openThread(root.threadId)
                                }
                            }
                        }
                    }

                    Repeater {
                        id: attachmentRepeater
                        model: root.isStandalonePhoto ? [] : root.attachments

                        delegate: Item {
                            id: attDelegate

                            required property var modelData
                            readonly property int attIndex: Number(modelData.index ?? 0)
                            readonly property string attKind: String(modelData.kind ?? "file")
                            readonly property string attName: String(modelData.name ?? "attachment")
                            readonly property string attSizeText: String(modelData.sizeText ?? "")
                            readonly property string previewState: String(modelData.previewState ?? "none")
                            readonly property url previewUrl: modelData.previewUrl ?? ""
                            readonly property string previewError: String(modelData.previewError ?? "")
                            readonly property string chipLabel: attSizeText !== ""
                                                                ? attName + " · " + attSizeText
                                                                : attName

                            Layout.maximumWidth: root.maxContentWidth
                            implicitWidth: attLoader.implicitWidth
                            implicitHeight: attLoader.implicitHeight

                            ColumnLayout {
                                id: attLoader
                                spacing: 4

                                Rectangle {
                                    id: photoNoneChip
                                    objectName: "attachmentPhotoNoneChip"
                                    visible: attDelegate.attKind === "photo"
                                             && attDelegate.previewState === "none"
                                    radius: 8
                                    color: root.fromMe && !root.sendFailed
                                           ? Qt.alpha(root.accentTextColor, 0.16)
                                           : Qt.alpha(root.palette.text, 0.08)
                                    implicitWidth: Math.min(root.maxContentWidth, photoNoneLabel.implicitWidth + 16)
                                    implicitHeight: photoNoneLabel.implicitHeight + 12

                                    Label {
                                        id: photoNoneLabel
                                        anchors.centerIn: parent
                                        width: Math.min(implicitWidth, root.maxContentWidth - 16)
                                        elide: Text.ElideRight
                                        text: attDelegate.chipLabel + " · click to load"
                                        color: root.bubbleTextColor
                                    }

                                    MouseArea {
                                        anchors.fill: parent
                                        cursorShape: Qt.PointingHandCursor
                                        onClicked: root.bridge.loadPreview(root.messageId, attDelegate.attIndex)
                                    }
                                }

                                RowLayout {
                                    id: photoLoadingRow
                                    objectName: "attachmentPhotoLoading"
                                    visible: attDelegate.attKind === "photo"
                                             && attDelegate.previewState === "loading"
                                    spacing: 6

                                    BusyIndicator {
                                        running: parent.visible
                                        implicitWidth: 18
                                        implicitHeight: 18
                                    }

                                    Label {
                                        text: qsTr("Loading %1…").arg(attDelegate.attName)
                                        color: root.bubbleTextColor
                                        elide: Text.ElideRight
                                        Layout.maximumWidth: root.maxContentWidth - 28
                                    }
                                }

                                Rectangle {
                                    id: photoReadyBox
                                    visible: attDelegate.attKind === "photo"
                                             && attDelegate.previewState === "ready"
                                    radius: 8
                                    color: root.fromMe && !root.sendFailed
                                           ? Qt.alpha(root.accentTextColor, 0.12)
                                           : Qt.alpha(root.palette.text, 0.05)
                                    border.width: 1
                                    border.color: root.fromMe && !root.sendFailed
                                                  ? Qt.alpha(root.accentTextColor, 0.25)
                                                  : Qt.alpha(root.palette.text, 0.14)
                                    implicitWidth: previewImage.width + 4
                                    implicitHeight: previewImage.height + 4

                                    Image {
                                        id: previewImage
                                        objectName: "attachmentPreviewImage"
                                        anchors.centerIn: parent
                                        source: photoReadyBox.visible ? attDelegate.previewUrl : ""
                                        asynchronous: true
                                        cache: false
                                        fillMode: Image.PreserveAspectFit
                                        width: Math.min(root.maxContentWidth - 4,
                                                        Math.max(120, implicitWidth))
                                        height: implicitWidth > 0
                                                ? Math.min(240, Math.max(80, width * (implicitHeight / implicitWidth)))
                                                : 120

                                        MouseArea {
                                            objectName: "attachmentPreviewMouseArea"
                                            anchors.fill: parent
                                            cursorShape: Qt.PointingHandCursor
                                            onClicked: root.bridge.openAttachment(root.messageId,
                                                                                  attDelegate.attIndex)
                                        }
                                    }
                                }

                                Rectangle {
                                    id: fallbackChip
                                    objectName: "attachmentOpenChip"
                                    visible: (attDelegate.attKind === "photo"
                                              && attDelegate.previewState === "failed")
                                             || attDelegate.attKind === "file"
                                    radius: 8
                                    color: root.fromMe && !root.sendFailed
                                           ? Qt.alpha(root.accentTextColor, 0.16)
                                           : Qt.alpha(root.palette.text, 0.08)
                                    implicitWidth: Math.min(root.maxContentWidth, fallbackLabel.implicitWidth + 16)
                                    implicitHeight: fallbackLabel.implicitHeight + 12

                                    Label {
                                        id: fallbackLabel
                                        anchors.centerIn: parent
                                        width: Math.min(implicitWidth, root.maxContentWidth - 16)
                                        elide: Text.ElideRight
                                        text: attDelegate.attKind === "photo" && attDelegate.previewError !== ""
                                              ? attDelegate.chipLabel + " (preview failed)"
                                              : attDelegate.chipLabel
                                        color: root.bubbleTextColor
                                    }

                                    MouseArea {
                                        anchors.fill: parent
                                        cursorShape: Qt.PointingHandCursor
                                        onClicked: root.bridge.openAttachment(root.messageId,
                                                                              attDelegate.attIndex)
                                    }
                                }

                                Rectangle {
                                    id: missingChip
                                    objectName: "attachmentMissingChip"
                                    visible: attDelegate.attKind === "missing"
                                    radius: 8
                                    opacity: 0.65
                                    color: root.fromMe && !root.sendFailed
                                           ? Qt.alpha(root.accentTextColor, 0.12)
                                           : Qt.alpha(root.palette.text, 0.06)
                                    implicitWidth: Math.min(root.maxContentWidth, missingLabel.implicitWidth + 16)
                                    implicitHeight: missingLabel.implicitHeight + 12

                                    Label {
                                        id: missingLabel
                                        anchors.centerIn: parent
                                        width: Math.min(implicitWidth, root.maxContentWidth - 16)
                                        elide: Text.ElideRight
                                        text: attDelegate.attName + " (missing)"
                                        font.italic: true
                                        color: root.bubbleTextColor
                                    }
                                }
                            }
                        }
                    }

                    TextEdit {
                        id: bodyTextEdit
                        objectName: "bodyTextEdit"
                        visible: root.bodyDisplayText !== ""
                        readOnly: true
                        selectByMouse: true
                        wrapMode: TextEdit.Wrap
                        text: root.bodyDisplayText
                        color: root.bubbleTextColor
                        selectedTextColor: root.accentTextColor
                        selectionColor: root.fromMe && !root.sendFailed
                                        ? Qt.alpha(root.accentTextColor, 0.35)
                                        : root.accentColor
                        font.italic: root.isUnsent || root.isUnsupported
                        Layout.preferredWidth: Math.min(implicitWidth, root.maxContentWidth)
                    }
                }
            }

            Rectangle {
                id: standalonePhotoCard
                objectName: "standalonePhotoCard"
                readonly property real maxCardWidth: Math.min(280, root.maxBubbleWidth)
                readonly property real maxCardHeight: 260
                readonly property real naturalWidth: standalonePreviewImage.implicitWidth > 0
                                                     ? standalonePreviewImage.implicitWidth
                                                     : 160
                readonly property real naturalHeight: standalonePreviewImage.implicitHeight > 0
                                                      ? standalonePreviewImage.implicitHeight
                                                      : 120
                readonly property real fitScale: {
                    const maxScale = Math.min(maxCardWidth / naturalWidth,
                                              maxCardHeight / naturalHeight)
                    const minScale = Math.max(1.0, Math.min(80 / naturalWidth, 80 / naturalHeight))
                    return Math.min(maxScale, Math.max(Math.min(1.0, maxScale), minScale))
                }
                readonly property color cornerMaskColor: root.isCurrentSearchMatch
                                                         ? Qt.tint(root.palette.base,
                                                                   Qt.alpha(root.accentColor, 0.14))
                                                         : root.palette.base

                visible: root.isStandalonePhoto
                z: 1
                anchors.top: parent.top
                anchors.right: root.fromMe ? parent.right : undefined
                anchors.left: root.fromMe ? undefined : parent.left
                implicitWidth: Math.max(48, Math.min(maxCardWidth, Math.round(naturalWidth * fitScale)))
                implicitHeight: Math.max(48, Math.min(maxCardHeight, Math.round(naturalHeight * fitScale)))
                radius: 14
                clip: true
                color: root.darkTheme ? Qt.rgba(1, 1, 1, 0.06) : Qt.rgba(0, 0, 0, 0.04)

                onCornerMaskColorChanged: standaloneCornerMask.requestPaint()

                Image {
                    id: standalonePreviewImage
                    objectName: root.isStandalonePhoto ? "attachmentPreviewImage" : ""
                    anchors.fill: parent
                    source: root.isStandalonePhoto
                            ? (root.attachments[0].previewUrl ?? "")
                            : ""
                    asynchronous: true
                    cache: false
                    fillMode: Image.PreserveAspectFit

                    MouseArea {
                        objectName: root.isStandalonePhoto ? "attachmentPreviewMouseArea" : ""
                        anchors.fill: parent
                        cursorShape: Qt.PointingHandCursor
                        onClicked: {
                            if (root.isStandalonePhoto) {
                                root.bridge.openAttachment(root.messageId,
                                                           Number(root.attachments[0].index ?? 0))
                            }
                        }
                    }
                }

                // Qt Quick Item::clip uses an axis-aligned box, so mask the four 14 px corners cleanly.
                Canvas {
                    id: standaloneCornerMask
                    anchors.fill: parent
                    z: 1
                    onWidthChanged: requestPaint()
                    onHeightChanged: requestPaint()
                    onVisibleChanged: {
                        if (visible) {
                            requestPaint()
                        }
                    }
                    Component.onCompleted: requestPaint()

                    onPaint: {
                        const ctx = getContext("2d")
                        ctx.reset()
                        if (width <= 0 || height <= 0) {
                            return
                        }
                        const r = Math.min(14, width / 2, height / 2)
                        ctx.fillStyle = standalonePhotoCard.cornerMaskColor

                        ctx.beginPath()
                        ctx.moveTo(0, 0)
                        ctx.lineTo(r, 0)
                        ctx.arc(r, r, r, -Math.PI / 2, Math.PI, true)
                        ctx.closePath()
                        ctx.fill()

                        ctx.beginPath()
                        ctx.moveTo(width, 0)
                        ctx.lineTo(width, r)
                        ctx.arc(width - r, r, r, 0, -Math.PI / 2, true)
                        ctx.closePath()
                        ctx.fill()

                        ctx.beginPath()
                        ctx.moveTo(width, height)
                        ctx.lineTo(width - r, height)
                        ctx.arc(width - r, height - r, r, Math.PI / 2, 0, true)
                        ctx.closePath()
                        ctx.fill()

                        ctx.beginPath()
                        ctx.moveTo(0, height)
                        ctx.lineTo(0, height - r)
                        ctx.arc(r, height - r, r, Math.PI, Math.PI / 2, true)
                        ctx.closePath()
                        ctx.fill()
                    }
                }

                Rectangle {
                    anchors.fill: parent
                    z: 2
                    radius: 14
                    color: "transparent"
                    border.width: root.isCurrentSearchMatch ? 2 : (root.isSearchMatch ? 1.5 : 1)
                    border.color: root.isCurrentSearchMatch
                                  ? root.accentColor
                                  : (root.isSearchMatch
                                     ? Qt.alpha(root.accentColor, 0.72)
                                     : Qt.alpha(root.palette.text, 0.12))
                }
            }

            Flow {
                id: reactionsFlow
                objectName: "reactionsFlow"
                // Compute natural row width from Repeater items instead of Flow.implicitWidth,
                // because Flow.implicitWidth depends on Flow.width once width is explicitly bound.
                property int _layoutRevision: 0
                readonly property real maxWidth: Math.max(0, bubbleContainer.width)
                readonly property real naturalWidth: {
                    if (_layoutRevision < 0 || reactionRepeater.count <= 0) {
                        return 0
                    }
                    let total = (reactionRepeater.count - 1) * spacing
                    for (let i = 0; i < reactionRepeater.count; ++i) {
                        const pill = reactionRepeater.itemAt(i)
                        if (pill) {
                            total += pill.implicitWidth
                        }
                    }
                    return Math.ceil(total)
                }

                visible: root.reactions.length > 0
                z: 2
                spacing: 3
                width: Math.min(maxWidth, naturalWidth)
                anchors.top: root.activeBubbleItem.top
                anchors.topMargin: -10
                x: {
                    const overlap = Math.min(18, root.activeBubbleItem.width * 0.5)
                    if (root.fromMe) {
                        return Math.max(0, root.activeBubbleItem.x + overlap - width)
                    }
                    return Math.min(Math.max(0, bubbleContainer.width - width),
                                    root.activeBubbleItem.width - overlap)
                }

                Repeater {
                    id: reactionRepeater
                    model: root.reactions
                    onItemAdded: reactionsFlow._layoutRevision += 1
                    onItemRemoved: reactionsFlow._layoutRevision += 1

                    delegate: Rectangle {
                        id: reactionPill
                        objectName: "reactionPill"

                        required property var modelData
                        readonly property string labelText: String(modelData.label ?? "")
                        readonly property bool isMine: Boolean(modelData.mine)

                        implicitWidth: reactionLabel.implicitWidth + 14
                        implicitHeight: reactionLabel.implicitHeight + 6
                        width: reactionsFlow.maxWidth > 0
                               ? Math.min(implicitWidth, reactionsFlow.maxWidth)
                               : implicitWidth
                        radius: implicitHeight / 2
                        color: isMine
                               ? root.accentColor
                               : Qt.tint(root.palette.base,
                                         root.darkTheme
                                         ? Qt.rgba(1, 1, 1, 0.16)
                                         : Qt.rgba(0, 0, 0, 0.07))
                        border.width: 1.5
                        border.color: root.palette.base

                        Label {
                            id: reactionLabel
                            objectName: "reactionLabel"
                            anchors.centerIn: parent
                            width: Math.min(implicitWidth, Math.max(0, reactionPill.width - 14))
                            elide: Text.ElideRight
                            horizontalAlignment: Text.AlignHCenter
                            text: reactionPill.labelText
                            color: reactionPill.isMine
                                   ? root.accentTextColor
                                   : root.palette.text
                            font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.85)
                        }
                    }
                }
            }

            Item {
                x: root.activeBubbleItem.x
                y: root.activeBubbleItem.y
                width: root.activeBubbleItem.width
                height: root.activeBubbleItem.height
                z: 3

                HoverHandler {
                    id: bubbleHoverHandler
                }

                ToolTip.visible: bubbleHoverHandler.hovered && root.timeText !== ""
                ToolTip.delay: 400
                ToolTip.text: root.timeText
            }
        }

        Button {
            id: threadFooterButton
            objectName: "threadFooterButton"
            visible: root.showThreadFooter
            text: "↳ " + root.threadFooterText
            flat: true
            hoverEnabled: true
            padding: 0
            implicitWidth: threadFooterLabel.implicitWidth + 12
            implicitHeight: Math.max(20, threadFooterLabel.implicitHeight + 4)
            Layout.alignment: root.fromMe ? Qt.AlignRight : Qt.AlignLeft
            onClicked: {
                if (root.threadId !== "") {
                    root.bridge.openThread(root.threadId)
                }
            }

            HoverHandler {
                cursorShape: Qt.PointingHandCursor
            }

            background: Rectangle {
                radius: 6
                color: threadFooterButton.hovered
                       ? Qt.alpha(root.accentColor, 0.14)
                       : "transparent"
            }

            contentItem: Label {
                id: threadFooterLabel
                text: threadFooterButton.text
                font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.85)
                font.bold: true
                color: root.accentColor
                horizontalAlignment: Text.AlignHCenter
                verticalAlignment: Text.AlignVCenter
            }
        }

        RowLayout {
            id: footerRow
            objectName: "footerRow"
            visible: (root.hasSendState && root.sendStateText !== "")
                     || root.deliveryText !== ""
                     || root.canRetry
            spacing: 8
            Layout.alignment: root.fromMe ? Qt.AlignRight : Qt.AlignLeft

            Label {
                id: sendStateLabel
                objectName: "sendStateLabel"
                visible: root.hasSendState && root.sendStateText !== ""
                text: root.sendStateText
                font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.85)
                color: root.sendFailed ? "#c44536" : Qt.alpha(root.palette.text, 0.72)
            }

            Label {
                id: deliveryLabel
                objectName: "deliveryLabel"
                visible: root.deliveryText !== ""
                text: root.deliveryText
                font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.85)
                color: root.deliveryFailed ? "#c44536" : Qt.alpha(root.palette.text, 0.72)
            }

            Button {
                id: retryButton
                objectName: "retryButton"
                visible: root.canRetry
                text: qsTr("Edit / Retry")
                flat: true
                hoverEnabled: true
                padding: 0
                implicitWidth: retryLabel.implicitWidth + 12
                implicitHeight: Math.max(20, retryLabel.implicitHeight + 4)
                onClicked: root.bridge.retryFailedMessage(root.messageId)

                background: Rectangle {
                    radius: 6
                    color: retryButton.hovered
                           ? Qt.alpha(root.accentColor, 0.14)
                           : "transparent"
                }

                contentItem: Label {
                    id: retryLabel
                    text: retryButton.text
                    font.pointSize: Math.max(8, bodyTextEdit.font.pointSize * 0.85)
                    font.bold: true
                    color: root.accentColor
                    horizontalAlignment: Text.AlignHCenter
                    verticalAlignment: Text.AlignVCenter
                }
            }
        }
    }
}
