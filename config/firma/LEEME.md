# Claves públicas de firma

`principal.pub` y `reserva.pub` van compiladas en el kernel. Cada una junta una
clave Ed25519 y otra ML-DSA-65, y una firma sólo vale si lo es con las dos.
`cargo xtask firma-crear principal|reserva` las crea. Las privadas quedan
cifradas en `~/.config/soso-firma` y nunca deben entrar en este repositorio.

`version-minima` es el `soso-update` firmado más antiguo que admite el kernel.
Se sube sólo al publicar el arreglo de un fallo de seguridad del cliente.
