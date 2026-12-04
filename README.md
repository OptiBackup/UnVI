# UnVI

UnVI es una capa de compatibilidad nativa para ejecutar GTA VI en Windows. El
runtime desplegable es una única DLL, `unvi.dll`; los crates Rust separan sus
responsabilidades durante el desarrollo. `unvi-patcher.exe` es una herramienta
independiente que analiza imágenes PE32+ y prepara redirecciones reversibles de
imports.

UnVI **no es un emulador de Xbox Series X|S**. Implementa los contratos Xbox/GDK
que necesita el título y adapta sus operaciones a APIs nativas de Windows,
especialmente Direct3D 12, solo cuando la equivalencia semántica es válida.

El objetivo completo, la estrategia de reutilización de Victory, la arquitectura
de crates, el estado de cada API, las reglas de seguridad del patcher PE, el
ejecutable candidato, las validaciones y el roadmap están documentados en
[`docs/UNVI-MASTER-PLAN.md`](docs/UNVI-MASTER-PLAN.md).

## Workspace Rust

- `unvi-core`: clasificación de módulos, identidad de símbolos, estados de implementación/ABI y aliases sin colisiones.
- `unvi-pe`: lector PE32+ local y escritor reversible de imports; el lector está adaptado de código fuente de Victory.
- `unvi-runtime`: inicialización y resolución dinámica con identidad lógica de módulo.
- `unvi-dsp`: cinco wrappers de `chad.dll`; el procesamiento DSP real sigue incompleto.
- `unvi-memory`: primitivas de memoria virtual Windows y port XMem host-backed.
- `unvi-xg`: layouts de texturas, swizzle y port del texture-computer.
- `unvi-xbox`: XAPU, DirectStorage X, BCPack y prototipos internos AcpHal/XMA.
- `unvi-hooks`: hooks de punteros IAT/vtable y contrato pendiente para un backend inline.
- `unvi-graphics`: trazado acotado de llamadas gráficas D3D12/Xbox.
- `unvi-shaders`: fingerprints de shaders y estados de traducción.
- `unvi-diagnostics`: métricas y eventos acotados.
- `unvi-dll`: única `cdylib` de compatibilidad, emitida como `unvi.dll`.
- `apps/unvi-patcher`: analizador, planificador, patcher y unpatcher independientes.

Victory es una fuente de código y referencia técnica, no una dependencia
obligatoria del runtime. Se adaptaron a crates locales componentes PE, XMem,
XG, DirectStorage, BCPack, DSP y audio, conservando procedencia y licencias.
`unvi.dll` no depende de `victory-hle`, `victory-gpu`, `victory-formats`,
`victory-pe` ni de los crates de loader/shaders/pipelines de Victory.

## Compilación y pruebas

Desde `/unvi`:

```powershell
cargo fmt --all -- --check
cargo test --workspace --offline
cargo build --release --target x86_64-pc-windows-msvc -p unvi-dll -p unvi-patcher --offline
```

Los artefactos se generan en `target\x86_64-pc-windows-msvc\release\`:
`unvi.dll` y `unvi-patcher.exe`.

## Comandos del patcher

```powershell
unvi-patcher analyze GameScarlet.exe --json GameScarlet.unvi-report.json
unvi-patcher plan GameScarlet.exe --json GameScarlet.unvi-plan.json
unvi-patcher patch GameScarlet.exe --output GameScarlet.unvi.exe
unvi-patcher unpatch GameScarlet.unvi.exe --output GameScarlet.restored.exe
```

`patch` exige un perfil de compilación aprobado por SHA-256 y una implementación
con ABI verificada para cada import del descriptor que se redirige. Rechaza
imágenes firmadas con Authenticode y conflictos con delay imports. Añade una
sección `.unvi` de solo lectura, conserva los RVA de los slots IAT existentes,
limpia metadata bound-import obsoleta, registra un journal de reversión, escribe
una copia nueva y verifica el resultado. Nunca sobrescribe el ejecutable fuente.

## Estado actual — 29-11-2026

- Las compilaciones Release x64 de `unvi.dll` y `unvi-patcher.exe` están verificadas.
- La DLL tiene 44 exports, incluidos los 9 aliases de AcpHal y el wrapper del serializador D3D12.
- Se validaron en Windows las redirecciones IAT de prueba para `XMemVirtualAlloc` y `D3D12SerializeVersionedRootSignature` con los argumentos observados en el dump. Ambos bindings tienen ABI verificada para el candidato. `D3D12XboxCreateDevice` y `D3D12ConfigureVirtualMemoryX` siguen pendientes.
- El patcher distingue la evidencia de ABI del candidato de la aprobación para redirección. El plan actual tiene cero redirecciones aprobadas.
- El adaptador interno de `CreateCommandQueueX` creó las cuatro colas compute del caso de prueba con D3D12 nativo. Falta el proxy COM Xbox que exponga esas colas al juego.
- Los hooks IAT/vtable funcionan; todavía no hay backend de detours inline x64.
- El trazado gráfico requiere llamadas explícitas; el wrapper de root signatures no constituye un backend D3D12 ni intercepta automáticamente las llamadas del juego. La traducción de shaders no está implementada.
- La suite del workspace pasó con 169 pruebas y 9 omitidas por defecto. Pasaron las pruebas IAT de XMem y del serializador en ejecutables propios de prueba.
- `game_scarlett_master.exe` es un candidato preliminar, no el `GameScarlet.exe` solicitado; su perfil sigue sin aprobar.
- En el dump de referencia, el plan registra 587 imports en 68 descriptores, con 13 ABI confirmadas para el candidato y 24 símbolos pendientes.
- No se parcheó ni ejecutó ningún ejecutable del juego.

Consulta `reports/implementation-gap-2026-11-29.md` para el estado técnico
resumido y el documento maestro para la arquitectura y el roadmap completos.

