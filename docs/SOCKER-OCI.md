# Importación OCI en Socker (fase inicial)

El conversor host `scripts/socker-oci-import.py` transforma un OCI Image
Layout local en el formato que ya acepta `socker imagen instalar`. No
requiere Docker Engine ni modifica el kernel.

```sh
# En Linux, con skopeo y una imagen nativa previamente publicada:
skopeo copy docker://REGISTRO/IMAGEN:TAG oci:./oci-layout:demo
python3 scripts/socker-oci-import.py ./oci-layout ./demo --tag demo
python3 scripts/test-socker-oci-import.py
```

Transfiere el árbol completo demo (incluidos rootfs y socker-image.txt)
al sistema Soso por el mecanismo de transferencia disponible. Si queda
en /tmp/demo, en Soso:

```sh
socker imagen instalar /tmp/demo
socker run --base vacia --imagen demo prueba
```

La imagen debe declarar os=soso y architecture=amd64, contener ejecutables
compilados para la ABI Soso y un comando absoluto. Se combinan Entrypoint
y Cmd; se conservan Env y WorkingDir en los metadatos de Socker.

Se comprueban tamaño y SHA-256 de manifiesto, configuración y capas, además
del diff_id de cada capa descomprimida. Las capas tar y tar+gzip se fusionan
en orden, con whiteouts y directorios opacos. No se publican conversiones
fallidas. El destino debe ser nuevo y su directorio padre de confianza.

Limitaciones deliberadas: importación en host, no pull nativo; manifiesto
único (seleccionable por tag), sin índices anidados; sin enlaces duros, ficheros
especiales, zstd, permisos Unix, usuarios distintos de root ni volúmenes
OCI. Linux amd64 requiere --allow-linux; la ejecución sigue siendo experimental. No verifica firmas ni procedencia: los
digests comprueban integridad, no autenticidad. No es una certificación
de conformidad OCI. El procesamiento limita también el conjunto de la imagen: 128 capas, 1 GiB comprimido, 2 GiB expandido, 100 000 entradas y límites de profundidad, componentes y manifiestos de enlaces. Los blobs y metadatos se abren sin seguir enlaces simbólicos en el layout; se rechazan ficheros especiales y entradas tar dispersas. El padre del destino sigue siendo de confianza. Importar sólo imágenes de confianza hasta validar las demás fronteras de seguridad.

Próximos hitos: pruebas QEMU de una imagen con ELF nativo real, integración
del importador en Socker, cliente de registros HTTPS y caché de blobs.

## Enlaces simbólicos

El conversor conserva los destinos en `socker-links.txt` (SOCKER-LINKS v1, rutas relativas y destinos UTF-8 codificados en hexadecimal). Transfiere el árbol completo, incluido este fichero; Socker valida los padres y crea inodos FT_SYMLINK en rootfs al instalar. No se crean enlaces en el host ni se siguen durante la extracción. Se conservan enlaces rotos y cíclicos, salvo que sean el entrypoint Linux. Las entradas tar bajo un padre simbólico se rechazan. Los destinos absolutos se interpretan en la raíz virtual al ejecutar dentro de Socker.

## Enlaces duros

El conversor conserva grupos de inodos regulares mediante `socker-hardlinks.txt` (SOCKER-HARDLINKS v1, alias y ruta canónica relativa en hexadecimal). La extracción mantiene la identidad de los ficheros en un directorio temporal privado; se recalculan los grupos después de aplicar whiteouts, reemplazos y marcado ELF. Transfiere el árbol completo, incluido el manifiesto. Socker valida las rutas y crea los enlaces nativos antes de los simbólicos. No se admiten destinos absolutos, ascendentes, simbólicos, directorios, ausentes ni referencias adelantadas; el destino debe existir al procesar la entrada tar. Se mantiene el límite L6e de 1 MiB para ficheros enlazados. La escritura con copy-up compartido entre aliases de capas inferiores no está soportada todavía.

## Aceptación Alpine (experimental)

`SOSO_ALPINE_OCI_FIXTURE=1 cargo xtask test -- --guest sys --only init,elf-pie` ejecuta la aceptación real: copia Alpine 3.22 amd64 con skopeo, registra su digest, convierte el layout OCI, transfiere rootfs y manifiestos a Soso e instala con Socker. Comprueba BusyBox echo, lectura de /etc/alpine-release y /bin/sh -c. Requiere skopeo, Python, acceso al registro y QEMU. La etiqueta de distribución es mutable; el digest se registra en el CI. No implica compatibilidad general con Alpine, apk, redes o todos los applets. El CI debe pasar antes de declarar alcanzado el hito.
