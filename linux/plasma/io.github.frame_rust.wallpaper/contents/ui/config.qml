import QtCore
import QtQuick
import QtQuick.Controls as QQC2
import QtQuick.Layouts
import org.kde.kirigami as Kirigami

Kirigami.FormLayout {
    id: root
    property alias formLayout: root
    property var configDialog
    property var wallpaperConfiguration
    signal configurationChanged()
    twinFormLayouts: parentLayout

    ManagerAction { id: openFrame }

    QQC2.Button {
        icon.name: openFrame.icon.name
        icon.source: StandardPaths.locate(StandardPaths.GenericDataLocation,
                                          "icons/hicolor/256x256/apps/io.github.frame_rust.Manager.png")
        icon.color: "transparent"
        text: openFrame.text
        enabled: openFrame.visible
        onClicked: openFrame.trigger()
    }

    QQC2.Label {
        Layout.fillWidth: true
        wrapMode: Text.Wrap
        text: {
            if (!openFrame.installed)
                return qsTr("Install the Frame application to open it from here.")
            if (!openFrame.visible || openFrame.launchFailed)
                return qsTr("Apply these settings, then open Frame from the application menu.")
            return qsTr("Apply these settings, then choose a wallpaper in Frame.")
        }
    }
}
