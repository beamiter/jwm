#include <QApplication>
#include <QFileDialog>
#include <QJsonArray>
#include <QKeySequence>
#include <QPointer>
#include <QJsonDocument>
#include <QJsonObject>
#include <QShortcut>
#include <QTimer>
#include <QUrl>
#include <QWidget>

#include <cstdio>

static void printReceipt(const QJsonObject &object) {
    std::puts(QJsonDocument(object).toJson(QJsonDocument::Compact).constData());
    std::fflush(stdout);
}

int main(int argc, char **argv) {
    QApplication app(argc, argv);
    if (argc != 6 || !app.platformName().startsWith(QStringLiteral("wayland")))
        return 2;
    app.setQuitOnLastWindowClosed(false);
    QWidget caller;
    caller.setWindowTitle(QString::fromUtf8(argv[2]));
    caller.resize(390, 230);
    caller.show();
    auto *poll = new QTimer(&caller);
    QObject::connect(poll, &QTimer::timeout, &caller, [&app, &caller, poll] {
        if (caller.isActiveWindow() && app.applicationState() == Qt::ApplicationActive) {
            poll->stop();
            printReceipt({{"phase","caller-ready"},{"platform",app.platformName()}});
        }
    });
    poll->start(50);
    bool started = false, finished = false;
    QPointer<QFileDialog> pendingDialog;
    auto *returnPoll = new QTimer(&caller);
    QObject::connect(returnPoll, &QTimer::timeout, &caller, [&] {
        if (!pendingDialog && !QApplication::activeModalWidget() &&
            caller.isActiveWindow() && app.applicationState() == Qt::ApplicationActive) {
            returnPoll->stop();
            printReceipt({{"phase","caller-return-ready"},{"platform",app.platformName()}});
        }
    });
    QShortcut openShortcut(QKeySequence(Qt::Key_K), &caller);
    QShortcut returnShortcut(QKeySequence(Qt::Key_U), &caller);
    QObject::connect(&openShortcut, &QShortcut::activated, &caller, [&] {
        if (started || !caller.isActiveWindow()) { app.exit(3); return; }
        started = true;
        printReceipt({{"phase","open-key"},{"platform",app.platformName()}});
        const bool save = QString::fromUtf8(argv[1]) == QStringLiteral("save");
        auto *dialog = new QFileDialog(&caller, QString::fromUtf8(argv[3]), QString::fromUtf8(argv[4]));
        pendingDialog = dialog;
        dialog->setAcceptMode(save ? QFileDialog::AcceptSave : QFileDialog::AcceptOpen);
        dialog->setFileMode(save ? QFileDialog::AnyFile : QFileDialog::ExistingFile);
        dialog->setLabelText(QFileDialog::Accept, QStringLiteral("JWM verify chosen file"));
        if (save) dialog->selectFile(QString::fromUtf8(argv[5]));
        QObject::connect(dialog, &QFileDialog::finished, &app, [&,dialog](int result) {
            if (finished) { app.exit(4); return; }
            finished = true;
            const bool accepted = result == QDialog::Accepted;
            QJsonArray urls;
            if (accepted)
                for (const auto &url : dialog->selectedUrls())
                    urls.append(url.toString(QUrl::FullyEncoded));
            printReceipt({{"phase","closed"},{"accepted",accepted},{"urls",urls},
                          {"platform",app.platformName()}});
            dialog->deleteLater();
            returnPoll->start(50);
        });
        dialog->open();
    });
    QObject::connect(&returnShortcut, &QShortcut::activated, &caller, [&] {
        if (!finished || !caller.isActiveWindow()) { app.exit(5); return; }
        printReceipt({{"phase","returned-key"},{"platform",app.platformName()}});
        app.quit();
    });
    return app.exec();
}
