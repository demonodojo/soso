# tokio (y mio) en soso

`tokio` 1.54.1 con `mio` 1.2.5, parcheados para `x86_64-unknown-soso`. El
reactor, los temporizadores, TCP, UDP, los canales y `spawn_blocking`
funcionan con el runtime multihilo (ver `../pruebas/tokio-net`).

## Cómo usarlo

```sh
ports/tokio/preparar.sh   # copia mio y tokio del registro a target/ports/src/ y aplica los parches
```

y en el `Cargo.toml` del programa:

```toml
[patch.crates-io]
mio = { path = "RUTA/soso/target/ports/src/mio-1.2.5" }
tokio = { path = "RUTA/soso/target/ports/src/tokio-1.54.1" }
```

Las versiones van fijadas: el parche es contra esas fuentes exactas.

## Qué cambia

**mio** (`mio.patch`): un backend nuevo, `src/sys/soso.rs`, más soso en las
ramas de descriptores de `net/`.

- El selector duerme en `SYS_ESPERAR`, con una entrada por interés armado
  (lectura, o el fd con `ESPERAR_ESCRITURA` para escritura).
- El kernel avisa por **nivel** y mio promete **flancos**. Se emula como en el
  selector `poll(2)` de mio: el interés que se notifica se desarma, y
  `IoSourceState::do_io` lo rearma cuando la operación devuelve `WouldBlock`.
  Sin esto, un socket siempre escribible despertaría al reactor en cada vuelta.
  Medido: 7 vueltas de `select` en 20 s de reposo con cuatro sockets
  esperando lecturas (`tokio-net --reposo`), y los hilos dormidos en `ps`.
- Registrar desde otro hilo, o `Waker::wake`, despierta a quien espera con un
  byte por una tubería (como mucho uno hasta que se vacía).
- `TcpStream::connect` **bloquea** hasta que la conexión se establece: soso no
  tiene `connect` no bloqueante. En 127.0.0.1 es inmediato; hacia fuera cuesta
  un viaje de ida y vuelta, y el hilo del runtime espera mientras tanto.
- Los descriptores salen de `std::os::soso::io` (`AsRawFd`, `FromRawFd`,
  `IntoRawFd`), que imita los nombres de `std::os::fd`.

**tokio** (`tokio.patch`):

- Sin `socket2` en soso (sólo sabe de Unix y Windows), y por tanto sin
  `TcpSocket` ni `linger`.
- `UdpSocket` sin las opciones que van por `socket2` (`tos_v4`, `peek_sender`
  da `Unsupported`).
- `into_std` y `AsRawFd` con `std::os::soso::io`.

## Lo que el kernel aportó para esto

- `SYS_ESPERAR` con `ESPERAR_ESCRITURA` y hasta 256 entradas.
- `SYS_TCP_SHUTDOWN` (`shutdown(Write)`): sin él, `tokio::io::copy` en un eco
  no termina nunca, porque el cliente no puede decir «ya no mando más».

## Límites

- 32 sockets UDP y 64 entradas TCP en todo el sistema; el selector admite 256
  intereses (dos por socket).
- No hay `tokio::process` ni `tokio::signal` (soso no es `cfg(unix)`).
