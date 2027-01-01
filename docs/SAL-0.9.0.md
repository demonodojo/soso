# Actualización a Sal 0.9.0 (2026-12-18)

- Release: https://github.com/demonodojo/sal/releases/tag/v0.9.0
- Versión anterior en Soso: 0.8.1.
- Compilador Linux, paquete nativo y Standard para Soso publicados.
- El catálogo de SAL ya anuncia sal 0.9.0 y contiene paquete.txt y paquete.pack.
- El paquete del catálogo contiene el compilador, sal-llc y SDK; no incluye todavía bin/standard. Standard se publica también como adjunto independiente de la release.

## Instalación en Soso

El origen de SAL ya figura en /etc/paquetes.conf:
`origen=https://raw.githubusercontent.com/demonodojo/sal/main/paquetes`.

```sh
soso-pkg instalar sal
sal --version
```

Si SAL ya está registrado como paquete, se puede usar `soso-pkg actualizar sal`.
La primera orden también sirve si el compilador venía con la imagen pero no estaba registrado.
El gestor consulta el índice, comprueba los manifiestos y los archivos y resuelve las dependencias.

## Construcción y validación

- `cargo xtask sal-build --cross-only`: compilador Linux y SDK de la etiqueta, sin paquete nativo.
- `cargo xtask sal-build`: añade el paquete nativo de los adjuntos de la release (PR #244).
- `cargo xtask test-sal`: pruebas en QEMU, incluida la compilación nativa.
- CI anterior a la integración: aplicación y pruebas host verdes en #241 y #242; PQC verde en #242.
- CI de main [50307339529](https://github.com/demonodojo/soso/actions/runs/50307339529): descarga de los adjuntos nativos, compilación del SDK y aplicaciones, qemu-sys y qemu-shards correctos; host-and-build falló.
- Nueva aceptación nativa: `sal-native.yml` comprueba hashes del catálogo y release, instala el paquete real con soso-pkg desde una réplica local, ejecuta Standard publicado, seis pruebas de concurrencia de la etiqueta y compila dos de ellas dentro de Soso.
- Pendiente: resultados del nuevo workflow y descarga HTTPS desde el guest real (la réplica local no prueba el transporte de red). Standard sigue fuera del paquete publicado 0.9.0.
- Los fallos del CI general observados afectan a SosoFS v12, Compose y Alpine (fcntl F_DUPFD); no se declaran resueltos por esta actualización.
