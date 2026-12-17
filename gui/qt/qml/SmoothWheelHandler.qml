pragma ComponentBehavior: Bound

import QtQuick

WheelHandler {
    id: root

    required property Flickable flickable

    // Detach WheelHandler's direct property scrolling so only flick() moves contentY.
    target: null
    orientation: Qt.Vertical

    onWheel: (event) => {
        if (event.pixelDelta.y !== 0 || event.angleDelta.y === 0
                || root.flickable.contentHeight <= root.flickable.height) {
            event.accepted = false
            return
        }

        const dir = event.angleDelta.y > 0 ? 1 : -1
        if ((dir > 0 && root.flickable.atYBeginning)
                || (dir < 0 && root.flickable.atYEnd)) {
            event.accepted = true
            return
        }

        const notches = event.angleDelta.y / 120.0
        const stepDistance = Math.abs(notches) * 140
        const decel = root.flickable.flickDeceleration
        const stepVelSq = 2 * decel * stepDistance
        // Flickable.verticalVelocity is positive as contentY increases, opposite flick()'s vy.
        const cur = -root.flickable.verticalVelocity
        const velSq = (cur * dir > 0) ? (cur * cur + stepVelSq) : stepVelSq
        const nextVel = Math.min(root.flickable.maximumFlickVelocity, Math.sqrt(velSq))

        root.flickable.flick(0, dir * nextVel)
        event.accepted = true
    }
}
