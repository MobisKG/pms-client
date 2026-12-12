//! Everything people read in the window and the tray menu, in ru, ky and en.

#[derive(Clone, Copy, PartialEq)]
pub enum Lang {
    Ru,
    Ky,
    En,
}

pub fn lang() -> Lang {
    let l = sys_locale::get_locale().unwrap_or_default().to_lowercase();
    if l.starts_with("ky") {
        Lang::Ky
    } else if l.starts_with("en") {
        Lang::En
    } else {
        Lang::Ru
    }
}

pub fn t(lang: Lang, key: &str) -> &'static str {
    let (ru, ky, en) = match key {
        "title" => ("Сканер документов", "Документ сканери", "Document scanner"),
        "scan_qr" => (
            "Откройте приложение Rooms на телефоне: Меню › Сканировать QR-код, и наведите камеру на код.",
            "Телефондогу Rooms тиркемесин ачыңыз: Меню › QR-кодду скандоо, жана камераны кодго багыттаңыз.",
            "Open the Rooms app on your phone: Menu › Scan a QR code, and point the camera at the code.",
        ),
        "joins" => (
            "Сканер привяжется к объекту, в котором вы сейчас работаете в приложении.",
            "Сканер тиркемеде азыр иштеп жаткан объектиңизге туташат.",
            "The scanner joins the property you are working in on the phone.",
        ),
        "code" => ("Код", "Код", "Code"),
        "starting" => ("Подключение…", "Туташуу…", "Connecting…"),
        "no_server" => (
            "Нет связи с сервером Rooms. Повторим через несколько секунд.",
            "Rooms серверине байланыш жок. Бир нече секунддан кийин кайталайбыз.",
            "Cannot reach the Rooms server. Retrying in a few seconds.",
        ),
        "property" => ("Объект", "Объект", "Property"),
        "device" => ("Компьютер", "Компьютер", "Computer"),
        "server" => (
            "Связь с сервером",
            "Сервер менен байланыш",
            "Server connection",
        ),
        "online" => ("в сети", "тармакта", "online"),
        "connecting" => ("подключается…", "туташууда…", "connecting…"),
        "offline" => ("нет связи", "байланыш жок", "offline"),
        "devices" => ("Устройства", "Түзмөктөр", "Devices"),
        "no_devices" => (
            "Устройств пока нет. Подключите сканер или другое устройство кабелем USB.",
            "Азырынча түзмөк жок. Сканерди же башка түзмөктү USB кабели менен туташтырыңыз.",
            "No devices yet. Plug in the scanner or another device by USB.",
        ),
        "st_disconnected" => ("отключено", "өчүк", "disconnected"),
        "st_needs_driver" => ("нужен драйвер", "драйвер керек", "driver needed"),
        "st_error" => ("ошибка", "ката", "error"),
        "st_checking" => ("проверяется…", "текшерилүүдө…", "checking…"),
        "st_ready" => ("готов к работе", "иштөөгө даяр", "ready"),
        "st_busy" => (
            "занят другой программой",
            "башка программа ээлеп турат",
            "in use by another program",
        ),
        "busy_with" => (
            "Сканер занят программой «{app}». Закройте её, в том числе значок у часов, и сканер заработает.",
            "Сканерди «{app}» программасы ээлеп турат. Аны, сааттын жанындагы белгисин да жабыңыз, ошондо сканер иштейт.",
            "The scanner is in use by {app}. Close it, including its icon by the clock, and the scanner will work.",
        ),
        "st_found" => (
            "найдено, не добавлено",
            "табылды, кошулган эмес",
            "found, not added",
        ),
        "pair_device" => ("Добавить", "Кошуу", "Add"),
        "forget" => ("Забыть", "Унутуу", "Forget"),
        "forget_ask" => (
            "Забыть устройство? Его придётся добавить заново.",
            "Түзмөктү унутасызбы? Аны кайра кошуу керек болот.",
            "Forget the device? It will have to be added again.",
        ),
        "download_driver" => ("Скачать драйвер", "Драйверди жүктөө", "Download driver"),
        "no_driver_link" => (
            "Компьютер не видит камеру сканера. Подключите кабель к другому порту USB и перезагрузите компьютер; не поможет — напишите в поддержку Rooms.",
            "Компьютер сканердин камерасын көрбөй жатат. Кабелди башка USB портуна сайып, компьютерди кайра иштетиңиз; жардам бербесе, Rooms колдоо кызматына жазыңыз.",
            "The computer does not see the scanner's camera. Plug the cable into another USB port and restart the computer; if that does not help, contact Rooms support.",
        ),
        "kind_document_scanner" => ("Сканер документов", "Документ сканери", "Document scanner"),
        "kind_key_encoder" => ("Выдача ключей", "Ачкыч берүү", "Key encoder"),
        "kind_camera" => ("Камера", "Камера", "Camera"),
        "queue" => ("Ждут отправки", "Жөнөтүүнү күтүүдө", "Waiting to upload"),
        "revoked" => (
            "Сканер отвязан от объекта. Привяжите его заново.",
            "Сканер объекттен ажыратылды. Кайра туташтырыңыз.",
            "The scanner was removed from the property. Pair it again.",
        ),
        "pair_again" => ("Привязать заново", "Кайра туташтыруу", "Pair again"),
        "sign_out" => ("Выйти", "Чыгуу", "Sign out"),
        "sign_out_ask" => (
            "Отвязать сканер от объекта? Кнопка «Скан» в кабинете пропадёт, пока его не привяжут снова.",
            "Сканерди объекттен ажыратасызбы? Кабинеттеги «Скан» баскычы кайра туташмайынча жоголот.",
            "Remove the scanner from the property? The Scan button in the cabinet disappears until it is paired again.",
        ),
        "sign_out_unsent" => (
            "Не отправлено сканов: {n}. Мы попробуем отправить их сейчас; что не уйдёт, будет удалено.",
            "Жөнөтүлө элек скандар: {n}. Азыр жөнөтүп көрөбүз; кетпей калгандары өчүрүлөт.",
            "Scans not sent yet: {n}. We will try to send them now; the rest will be deleted.",
        ),
        "confirm_ask" => (
            "Привязать этот сканер к объекту?",
            "Бул сканерди объектке туташтырасызбы?",
            "Pair this scanner with the property?",
        ),
        "confirm_why" => (
            "Код отсканировали с телефона. Сканы паспортов будут уходить в этот объект. Если название чужое, нажмите «Нет».",
            "Код телефондон скандалды. Паспорттун скандары ушул объектке жөнөтүлөт. Аталышы бөтөн болсо, «Жок» баскычын басыңыз.",
            "Someone scanned the code with a phone. Passport scans will go to this property. If it is not yours, press No.",
        ),
        "confirm_yes" => ("Да, привязать", "Ооба, туташтыруу", "Yes, pair"),
        "confirm_no" => ("Нет", "Жок", "No"),
        "broken" => (
            "Программа не может начать работу. Проверьте, есть ли место на диске, и напишите в поддержку Rooms.",
            "Программа ишти баштай албай жатат. Дискте орун бар-жогун текшерип, Rooms колдоо кызматына жазыңыз.",
            "The program cannot start working. Check that the disk is not full and contact Rooms support.",
        ),
        "clock_off" => (
            "На компьютере неверное время. Исправьте дату и часы в настройках системы.",
            "Компьютердин убактысы туура эмес. Системанын жөндөөлөрүнөн датаны жана саатты оңдоңуз.",
            "This computer's clock is wrong. Correct the date and time in the system settings.",
        ),
        "last_scan" => ("Последний скан", "Акыркы скан", "Last scan"),
        "scan_waiting" => ("ждёт отправки", "жөнөтүүнү күтүүдө", "waiting to upload"),
        "scan_sent" => ("отправлен", "жөнөтүлдү", "sent"),
        "scan_rejected" => (
            "сервер не принял, отсканируйте ещё раз",
            "сервер кабыл алган жок, кайра скандаңыз",
            "refused by the server, scan again",
        ),
        "scan_failed" => ("не получился", "ишке ашкан жок", "failed"),
        "err_busy" => (
            "Сканер занят другой программой. Закройте её, в том числе значок у часов.",
            "Сканерди башка программа ээлеп турат. Аны, сааттын жанындагы белгисин да жабыңыз.",
            "Another program is using the scanner. Close it, including its icon by the clock.",
        ),
        "err_queue" => (
            "Накопилось слишком много неотправленных сканов. Проверьте интернет и повторите скан.",
            "Жөнөтүлбөгөн скандар өтө көп чогулду. Интернетти текшерип, кайра скандаңыз.",
            "Too many scans are waiting to upload. Check the internet connection and scan again.",
        ),
        "err_disk" => (
            "Скан не удалось сохранить. Освободите место на диске и повторите.",
            "Сканды сактоо мүмкүн болгон жок. Дисктен орун бошотуп, кайталаңыз.",
            "The scan could not be saved. Free some disk space and scan again.",
        ),
        "err_lamp" => (
            "Не включается подсветка сканера. Отсоедините кабель USB, подождите 5 секунд и подключите снова.",
            "Сканердин жарыгы күйбөй жатат. USB кабелин сууруп, 5 секунд күтүп, кайра сайыңыз.",
            "The scanner's light does not turn on. Unplug the USB cable, wait 5 seconds and plug it back in.",
        ),
        "err_not_found" => (
            "Камера сканера не найдена. Проверьте кабель USB или подключите его к другому порту.",
            "Сканердин камерасы табылган жок. USB кабелин текшериңиз же башка портко сайыңыз.",
            "The scanner's camera was not found. Check the USB cable or use another port.",
        ),
        "err_silent" => (
            "Сканер не отвечает. Отсоедините кабель USB, подождите 5 секунд и подключите снова.",
            "Сканер жооп бербей жатат. USB кабелин сууруп, 5 секунд күтүп, кайра сайыңыз.",
            "The scanner does not answer. Unplug the USB cable, wait 5 seconds and plug it back in.",
        ),
        "err_camera" => (
            "Камера сканера не работает. Переподключите кабель USB; не поможет — перезагрузите компьютер.",
            "Сканердин камерасы иштебей жатат. USB кабелин кайра сайыңыз; жардам бербесе, компьютерди кайра иштетиңиз.",
            "The scanner's camera does not work. Plug the USB cable in again; if that does not help, restart the computer.",
        ),
        "fatal" => (
            "RoomsClient не запустился. Перезагрузите компьютер; не поможет — отправьте этот текст в поддержку Rooms.",
            "RoomsClient иштеген жок. Компьютерди кайра иштетиңиз; жардам бербесе, бул текстти Rooms колдоо кызматына жөнөтүңүз.",
            "RoomsClient did not start. Restart the computer; if that does not help, send this text to Rooms support.",
        ),
        "yes" => ("Выйти", "Чыгуу", "Sign out"),
        "cancel" => ("Отмена", "Жокко чыгаруу", "Cancel"),
        "signing_out" => ("Выход…", "Чыгуу…", "Signing out…"),
        "open" => ("Открыть", "Ачуу", "Open"),
        "quit" => ("Закрыть программу", "Программаны жабуу", "Quit"),
        "hidden" => (
            "Окно можно закрыть: программа продолжит работать в фоне, значок — возле часов.",
            "Терезени жабууга болот: программа фондо иштей берет, белгиси сааттын жанында.",
            "You can close the window: the app keeps working in the background, icon next to the clock.",
        ),
        "update_downloading" => (
            "Скачивается обновление",
            "Жаңыртуу жүктөлүүдө",
            "Downloading update",
        ),
        "update_ready" => (
            "Обновление готово к установке",
            "Жаңыртуу орнотууга даяр",
            "Update ready to install",
        ),
        "update_restart" => ("Перезапустить", "Кайра иштетүү", "Restart"),
        "update_failed" => (
            "Не удалось обновить программу, попробуем позже",
            "Программаны жаңыртуу ишке ашкан жок, кийинчерээк аракет кылабыз",
            "Could not update the program, will try again later",
        ),
        _ => ("", "", ""),
    };
    match lang {
        Lang::Ru => ru,
        Lang::Ky => ky,
        Lang::En => en,
    }
}
