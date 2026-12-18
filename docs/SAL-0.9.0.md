# Actualización a Sal 0.9.0 (2026-12-18)

- Release: https://github.com/demonodojo/sal/releases/tag/v0.9.0
- Versión anterior en Soso: 0.8.1.
- Compilador Linux publicado; el catálogo de paquetes de Sal no contiene todavía `paquetes/sal/0.9.0`.
- El SDK de Soso ya exporta las funciones de ABI de hilos, futex y TLS. La compatibilidad efectiva requiere compilar y ejecutar pruebas.

## Seguimiento

- [x] Actualizar `config/sal-version`.
- [x] Separar la preparación cruzada del paquete del compilador nativo; nunca declarar completo un caché que sólo contiene la release Linux y las fuentes.
- [x] Añadir CI de compilación estricta (sin continue-on-error) y pruebas de escritorio en host.
- [ ] Verificar resultados de `cargo xtask sal-build --cross-only`: sal-contar, soso-gpu-prueba, soso-wm, soso-comp, gprim-prueba, demo-cliente, soso-mono, soso-files, hello y runtime.
- [ ] Verificar compilación de soso-crypto (experimental).
- [ ] Publicar el paquete Sal 0.9.0 nativo en el catálogo upstream y verificar su procedencia y manifiesto.
- [ ] Ejecutar `cargo xtask sal-build` y la suite Sal en QEMU, incluyendo compilación dentro de Soso y pruebas de concurrencia, memoria y criptografía.
- [ ] No fusionar la actualización de versión hasta que la ruta de construcción completa vuelva a estar operativa.

La compilación cruzada omite deliberadamente los dos binarios nativos; no certifica que el compilador ejecute en el guest. El CI de aplicaciones es independiente de las suites generales, que pueden tolerar errores de preparación de Sal.
