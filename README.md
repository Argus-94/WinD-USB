## Описание · Опис · Description

**Русский.** WinD-USB создаёт загрузочные USB-флешки с Windows и Linux прямо с телефона по USB OTG — без root. Для Windows ISO: один активный MBR-раздел типа 0xEF, FAT32, загрузка через Legacy BIOS или UEFI, большой `install.wim` автоматически делится на части `.swm`; есть необязательный обход требований Windows 11. Для Linux и других hybrid ISO — запись в режиме DD с проверкой загрузочной записи. После записи файлы проверяются по CRC.

**Українська.** WinD-USB створює завантажувальні USB-флешки з Windows і Linux просто з телефону через USB OTG — без root. Для Windows ISO: один активний MBR-розділ типу 0xEF, FAT32, завантаження через Legacy BIOS або UEFI, великий `install.wim` автоматично ділиться на частини `.swm`; є необов’язковий обхід вимог Windows 11. Для Linux та інших hybrid ISO — запис у режимі DD із перевіркою завантажувального запису. Після запису файли перевіряються за CRC.

**English.** WinD-USB writes bootable USB drives with Windows and Linux straight from your phone over USB OTG — no root required. Windows ISOs get one active 0xEF MBR partition, FAT32, Legacy BIOS/UEFI boot, and oversized `install.wim` files are split into `.swm` parts; an optional Windows 11 requirements bypass is available. Linux and other hybrid ISOs are written in DD mode after boot-record checks. Written files are verified by CRC read-back.

---

# WinD-USB
Создание загрузочной флешки с виндовс
