import QtCore
import QtQuick
import org.kde.plasma.core as PlasmaCore

PlasmaCore.Action {
    id: root

    readonly property string desktopId: "io.github.frame_rust.Manager.desktop"
    readonly property bool installed: StandardPaths.locate(StandardPaths.ApplicationsLocation,
                                                            desktopId).toString().length > 0
    // Some Plasma 6 installations omit the compatibility module. Keep the
    // wallpaper and its settings usable even when the launcher is unavailable.
    readonly property Component sourceType: installed
        ? Qt.createComponent("org.kde.plasma.plasma5support", "DataSource") : null
    property var apps: null
    property bool launchFailed: false

    text: qsTr("Open Frame")
    icon.name: "io.github.frame_rust.Manager"
    visible: sourceType?.status === Component.Ready
    onTriggered: {
        // Loading the entire application menu on every screen at login is costly.
        if (!apps)
            apps = sourceType.createObject(root, { engine: "apps" })
        const service = apps?.serviceForSource(desktopId)
        // A missing application may return a null service with no operations.
        launchFailed = !service?.operationNames.includes("launch")
        if (!launchFailed)
            service.startOperationCall(service.operationDescription("launch"))
    }
}
