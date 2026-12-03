#include <QCoreApplication>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QStringList>
#include <QVariant>

#include <cstdio>

int main(int argc, char **argv) {
    QCoreApplication app(argc, argv);
    if (argc != 2)
        return 2;
    auto bus = QDBusConnection::sessionBus();
    if (!bus.isConnected())
        return 3;
    auto call = QDBusMessage::createMethodCall(
        QStringLiteral("org.freedesktop.FileManager1"),
        QStringLiteral("/org/freedesktop/FileManager1"),
        QStringLiteral("org.freedesktop.FileManager1"),
        QStringLiteral("ShowItems"));
    call << QVariant::fromValue(QStringList{QString::fromUtf8(argv[1])})
         << QStringLiteral("");
    const auto result = bus.call(call, QDBus::Block, 8000);
    if (result.type() != QDBusMessage::ReplyMessage || !result.arguments().isEmpty()) {
        std::fprintf(stderr, "%s: %s\n", qPrintable(result.errorName()), qPrintable(result.errorMessage()));
        return 1;
    }
    std::printf("Qt %s\n", qVersion());
    return 0;
}
