#include <QApplication>
#include <QFileDialog>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QUrl>
#include <QTimer>

#include <cstdio>

int main(int argc, char **argv) {
    QApplication app(argc, argv);
    if (argc != 6)
        return 2;
    app.setQuitOnLastWindowClosed(false);
    // Qt 6.4 discovers the FileChooser version asynchronously. Open the
    // dialog from the application loop, as a normal user action would.
    QTimer::singleShot(250, &app, [&app, argv] {
        const QString mode = QString::fromUtf8(argv[1]);
        auto *dialog = new QFileDialog(nullptr, QString::fromUtf8(argv[2]), QString::fromUtf8(argv[3]));
        const bool save = mode == QStringLiteral("save");
        dialog->setAcceptMode(save ? QFileDialog::AcceptSave : QFileDialog::AcceptOpen);
        dialog->setFileMode(save ? QFileDialog::AnyFile :
            (mode == QStringLiteral("multiple") ? QFileDialog::ExistingFiles : QFileDialog::ExistingFile));
        if (save)
            dialog->selectFile(QString::fromUtf8(argv[4]));
        if (*argv[5])
            dialog->setLabelText(QFileDialog::Accept, QString::fromUtf8(argv[5]));
        QObject::connect(dialog, &QFileDialog::finished, &app, [&app, dialog](int result) {
            const bool accepted = result == QDialog::Accepted;
            QJsonArray urls;
            if (accepted)
                for (const auto &url : dialog->selectedUrls())
                    urls.append(url.toString(QUrl::FullyEncoded));
            const QByteArray receipt = QJsonDocument(QJsonObject{
                {QStringLiteral("accepted"), accepted},
                {QStringLiteral("urls"), urls},
                {QStringLiteral("qt_version"), QString::fromLatin1(qVersion())},
            }).toJson(QJsonDocument::Compact);
            std::puts(receipt.constData());
            dialog->deleteLater();
            app.exit(0);
        });
        dialog->open();
    });
    return app.exec();
}
