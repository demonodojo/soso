# Cambios de soso sobre `acpi` 6.1.1

Copia de [rust-osdev/acpi](https://github.com/rust-osdev/acpi) 6.1.1 (MIT o
Apache-2.0, ver `LICENCE-*`). La usa `crates/soso-bateria` para ejecutar en el
kernel los métodos de batería de la placa. Los cambios, todos en `src/aml/`:

1. **Regiones de usuario (`EmbeddedControl`, SMBus…).** El crate dejaba
   instalar un `RegionHandler` pero nunca lo llamaba («Custom region handlers
   aren't actually supported yet»), y el trait no recibía el desplazamiento.
   Ahora `RegionHandler` es `read/write(región, desplazamiento, anchura)` en
   bytes y `do_native_region_read/write` lo llama. Sin esto no se lee ninguna
   batería: casi todas viven en el EC. Ni la 7.0.0-pre2 lo tiene.
2. **`Store (x, Index (paquete, n))`.** Guardar a través de una referencia
   `RefOf` devolvía `LibUnimplemented`. Es como rellenan su paquete casi
   todos los `_BST`/`_BIF`. Si `x` es un campo, se guarda su valor leído.
3. **Errores en vez de pánicos.** Los `panic!()`, `todo!()` y `unreachable!()`
   sin mensaje pasan a `return Err(AmlError::LibUnimplemented)` (también los de
   anchuras de acceso imposibles y las conversiones de `object.rs`), `Store` a
   un objeto que no sabe es un error, y `Divide`/`Mod` por cero también. Los
   `BufferField` comprueban los límites del búfer antes de copiar bits. En el
   kernel un pánico tumba la máquina; un error sólo deja la batería sin leer.
4. **Candado global con plazo.** `acquire_global_lock` giraba para siempre si
   el firmware no soltaba el candado (y soltaba el mutex de AML en cada vuelta
   sin volver a cogerlo). Ahora reintenta durante ~100 ms y devuelve
   `MutexAcquireTimeout`.
5. **`FixedRegisters` opcional.** `Interpreter::new` lo toma como `Option`: sólo
   hace falta para avisar al firmware de que se soltó el candado global, y
   construirlo exige mapear la FADT entera. Sin él no se avisa.

Quedan `assert!`, `unwrap()` y algún `panic!` con mensaje sobre invariantes internas del intérprete (pila de
bloques, rutas absolutas); no dependen del AML de la placa.
