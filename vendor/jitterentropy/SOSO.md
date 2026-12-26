# Jitter RNG en Soso

Fuentes sin modificar de https://github.com/smuellerDD/jitterentropy-library,
commit `4e8fe9964d8e97967145d2b833efe420dd275e9e` (2026-12-11).
Las licencias y avisos originales están en `LICENSE`, `LICENSE.bsd` y
`LICENSE.gplv2`. Se usa en la sonda aislada `legacy-jitter-probe` y en
el fixture experimental `legacy-jitter-qemu-boot`, restringido a QEMU.
Se compila como freestanding a `-O0`, con SSE compatible con Nehalem y sin
red zone. La sonda no entrega los bytes obtenidos al generador del kernel;
el fixture virtual sí los utiliza para sembrar su DRBG limitado.
