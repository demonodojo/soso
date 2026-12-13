# D5: intérprete ELF nativo

Soso admite un PT_INTERP absoluto con nombre `/lib/ld-soso*.so`, resuelto en la raíz, capas y volúmenes del hijo. El intérprete debe ser ELF64 ET_DYN x86-64 autocontenido, con reubicaciones relativas si las necesita. No puede tener otro PT_INTERP. El programa principal ET_EXEC o ET_DYN se mapea sin aplicar sus reubicaciones; el intérprete recibe el control en ring 3.

## ABI nativo v1

RDI y RSI conservan el blob SOSA y su longitud. RDX contiene el entry del programa y RCX apunta a nueve u64 little-endian de solo lectura: magic 0x534f534f494e5450, versión 1, entry, PHDR, PHENT, PHNUM, base del intérprete, bias del programa, brk del programa. La pila conserva la convención SOSA. El intérprete debe preservar los argumentos y preparar RDX/RCX para los vectores de constructores/destructores al transferir control al CRT del programa (cero si no hay callbacks). No es el auxv Linux.

El kernel coloca el intérprete en una ventana fija de 32 MiB en 0x40000000 y limita los ficheros a 16 MiB. No permite TLS interpretado todavía. El intérprete debe resolver DT_NEEDED, reubicar y proteger el programa según sus necesidades. El fixture de CI demuestra una reubicación real hecha por el intérprete, no un ld.so general. El enlace nativo eager sin PT_INTERP sigue disponible.

## CI

`cargo xtask test -- --guest sys --only elf-pie` comprueba la transferencia, reubicación, ausencia de intérprete, rechazo de nombres Linux y cabeceras duplicadas y aislamiento Socker. No implica compatibilidad con musl/glibc: requieren pila Linux argc/argv/envp/auxv, syscalls Linux, TLS y un enlazador completo.
