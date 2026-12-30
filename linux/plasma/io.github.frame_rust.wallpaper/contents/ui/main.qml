import QtQuick
import org.kde.kirigami as Kirigami
import org.kde.plasma.plasmoid

WallpaperItem {
    contextualActions: [ManagerAction {}]

    // Stay opaque during login, while the worker is stopped and in previews.
    Rectangle {
        anchors.fill: parent
        color: Kirigami.Theme.backgroundColor
        visible: !display.output?.hasWallpaper
    }

    Loader {
        id: display
        // Avoid a static dependency on QtWayland.Compositor in previews.
        readonly property var output: item
        active: Qt.application.name === "plasmashell"
        source: "Display.qml"
        anchors.fill: parent
    }
}
