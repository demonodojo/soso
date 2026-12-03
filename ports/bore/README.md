# bore en soso

[bore](https://github.com/ekzhang/bore) 0.6.0 (`bore-cli`): un túnel TCP que
publica un puerto local a través de un servidor. Va entero sobre tokio.

```sh
ports/bore/preparar.sh
scripts/port-rust.sh target/ports/src/bore-cli-0.6.0/Cargo.toml
```

`preparar.sh` deja una copia del paquete en `target/ports/src/` con el tokio
parcheado ([../tokio](../tokio/)) en `[patch.crates-io]`. **No hay parche del
código de bore**; sólo se borra su `Cargo.lock` publicado, que fija tokio 1.28
y un clap que arrastra `rustix`/`errno` (no saben de soso). Con dependencias
actuales compila tal cual; `getrandom` 0.4 da aleatoriedad (los UUID de cada
conexión salen distintos).

## Probado (2026-12-03)

Servidor en el host, cliente en soso publicando el servidor HTTP del host:

```sh
# host
bore server --min-port 9100 --max-port 9110
python3 -m http.server 8765 --bind 127.0.0.1
# soso
bore local 8765 --local-host 10.0.2.2 --to 10.0.2.2 --port 9100
# host
curl http://127.0.0.1:9100/hola.txt          # «hola desde el host»
```

Tres peticiones en paralelo, bien; 8 MB por el túnel, idénticos (`cmp`), en
92 s. Esa lentitud no era de bore ni de tokio sino de la recepción TCP de soso
en QEMU: virtio-net declaraba a smoltcp ráfagas de un paquete y la ventana
anunciada quedaba en un segmento. Arreglado el mismo día: `std-net --descarga`
pasó de 79 KB/s a 13 MB/s y `tokio-net --descarga` de 95 KB/s a 6,6 MB/s (el
túnel no se ha vuelto a medir).

## Límites

- Hacer de servidor dentro de soso necesita que el host llegue al 7835 y a
  los puertos del túnel: con `cargo xtask run` sólo se reenvían 22 y 7.
- Las marcas de tiempo del registro salen con segundos exactos: el
  `SystemTime` de soso no tiene más resolución.
