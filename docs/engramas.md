# Engramas: recuerdos usados juntos

[English version](engrams.md)

Un engrama es un grupo de recuerdos que se usan juntos: un incidente, el
procedimiento que lo arregló y la persona que sabía qué opción cambiar.
Puede que no compartan palabras, ni significado, ni ningún hecho, así que
ni la búsqueda ni la expansión por el grafo llevan de uno a los otros. Un
engrama sí: una vez que existe, un recall que encuentra a un miembro puede
traer a los demás justo detrás.

Los engramas se refuerzan cada vez que se usan y se debilitan cuando no
(su fuerza se reduce a la mitad cada 90 días sin uso, calculado al leer).
No corre ningún modelo dentro del motor para nada de esto: conteo,
decaimiento y lecturas de índices. El diseño, sus mediciones y lo que
falta están en [roadmap/ENGRAMS.md](roadmap/ENGRAMS.md).

## De dónde salen

- **Declarados.** Un agente dice que unos recuerdos van juntos:
  `POST /v1/{ns}/engrams` `{members, reason}`, o la herramienta MCP
  `engram_create`. Declarar los mismos miembros otra vez refuerza el
  engrama en lugar de repetirlo.
- **Aprendidos** (desactivado por defecto). Un agente dice qué recuerdos
  usó juntos en una tarea: `POST /v1/{ns}/touch` `{ids, together: true}`,
  o la herramienta MCP `used_together`. Con `[engrams] learn` activo, cada
  par de ellos cuenta un uso; un par usado 4 veces (cada una dentro de una
  vida media de la anterior) se convierte en engrama, o se une a uno
  cuando el recién llegado se usó así de seguido con todos sus miembros.
  Los engramas que tienen dos o más de esos recuerdos se refuerzan.

Lo que recall solo devolvió no cuenta como uso: medido, forma grupos
equivocados, porque también se cuentan resultados que solo coincidían
igual de bien
([mediciones](benchmarks.md#engrams-phase-0-cratesgrafeno-memoryexamplesengram_qualityrs)).
Informa de los recuerdos que de verdad usaste, de dos a ocho cada vez.

Un recuerdo que recall trajo solo a través de un engrama no demuestra
que el engrama sea correcto: si contara junto con los demás, un engrama
equivocado se reforzaría cada vez que se sigue. Por eso, con el
aprendizaje activo, recall marca esos miembros durante un día; usados
juntos dentro de ese día, no refuerzan ese engrama ni cuentan como usados
con sus miembros (la respuesta de `used_together` los lista en
`held_back`) hasta que el agente los marca como útiles (`feedback` con
`useful` en MCP). Sus usos con otros recuerdos cuentan como siempre.

## Experiencias

Una tarea terminada y comprobada deja un engrama de los recuerdos que se
usaron en ella. Nombra la tarea al informar del uso (`used_together` con
`task`, o `POST /v1/{ns}/touch` con `task`); cuando la tarea esté hecha y
comprobada, guarda su checkpoint con `validated: true` (o llama a
`POST /v1/{ns}/experiences` `{task, members?, checkpoint?}`). Los
recuerdos usados, los más usados primero y hasta 12, forman un engrama de
origen `experience`, fuerza 0,7 (más que uno declarado) y la tarea como
motivo; el checkpoint queda a su lado con el rol `task`, no como miembro.
Hacerlo otra vez con los mismos recuerdos refuerza el engrama. Cuando
los mismos recuerdos ya forman otro engrama (declarado, aprendido o la
experiencia de otra tarea), ese engrama pasa a ser la experiencia de esta
tarea: su origen cambia a `experience`, la tarea pasa a ser su motivo (un
motivo declarado se guarda en `former_reason`), su fuerza sube a 0,7 si
era menor y `tasks` lista cada tarea comprobada con él. Una tarea nunca
validada no forma nada.

Un recuerdo que otro más nuevo reemplazó (un hecho `supersedes` vigente)
cuenta como el más nuevo allí donde se aprenden o forman engramas: usar el
runbook viejo refuerza el engrama del nuevo, y ningún engrama vuelve a
crecer alrededor de lo que ya no está vigente.

## Recall que los sigue

`engrams` en `recall` y `context` (HTTP y MCP) está desactivado por
defecto:

```json
{ "text": "la caída de orion", "engrams": true }
```

Las mejores coincidencias directas (5) traen a los otros miembros de sus
engramas, de fuerza 0,3 o más, justo detrás de ellas, hasta 5 por
coincidencia; después los resultados se cortan al límite, así que los
miembros ocupan el lugar de las coincidencias más débiles. El primer
resultado sigue primero, y los resultados mantienen su orden entre sí.
Cada miembro dice por qué volvió con una señal `engram` (en MCP, "used
together with …"). Se omiten los recuerdos archivados y los reemplazados,
los que quedan fuera de las etiquetas o el palacio pedidos y los que quien
pregunta no puede leer. `{"min_strength": 0.3, "max_members": 2,
"seeds": 3}` cambia los valores por defecto en una petición.

## Cómo cambian los engramas

- **Con el uso.** Cada uso refuerza un engrama; sin uso se debilita. El
  engrama recuerda además cuándo se usó cada miembro con el grupo: un
  miembro que no se usó con él en una vida media sale la próxima vez que
  se usa el grupo (un engrama conserva al menos los dos usados más
  recientemente).
- **Con lo que se sabe.** Cuando un miembro es reemplazado por un recuerdo
  más nuevo (un hecho `supersedes` vigente), el nuevo ocupa su lugar;
  cuando se archiva por obsoleto, sale; cuando resulta erróneo, sale y la
  fuerza del engrama se reduce a la mitad. `feedback`, `relate` y los
  vínculos de `remember` en MCP, y la creación de aristas por HTTP, lo
  hacen al momento; los cambios hechos de otra forma aparecen como
  `stale` en `maintain` y en `GET /v1/{ns}/engrams/weak`, y
  `engram_reconsolidate` (`POST /v1/{ns}/engrams/reconsolidate`) los
  aplica.
- **Con límites.** Un recuerdo tiene como mucho `max_per_memory` engramas
  (12): aprender uno más borra el más débil.

## En el palacio

El palacio sigue siendo la estructura que elige el agente; los engramas
nunca la cambian. Le muestran el camino entre salas:

- `palace_associate {room}`: las salas con cuyos recuerdos se usaron los
  de la sala, de la más fuerte a la más débil, con los recuerdos que hacen
  de puente, si ya hay una puerta entre ellas y los miembros que no están
  anclados en ningún sitio.
- `palace_walk` con `engrams: true` sigue a los miembros de los engramas
  además de las relaciones, un paso cada uno (un paso por un engrama
  lleva la etiqueta `engram`).
- `palace_review` propone una puerta (`leads_to`) entre dos salas sin
  ella cuyos recuerdos comparten engramas de fuerza total 1 o más;
  propone, no aplica.
- `palace_enter` empaqueta, tras los recuerdos de la sala y en el mismo
  presupuesto, las decisiones alrededor de la sala, las experiencias que
  contienen sus recuerdos y los recuerdos de otros sitios usados con ellos
  (`decisions`, `experiences`, `associated`: 5 de cada uno por defecto, 0
  para dejar uno fuera).

Las salas, los loci y los palacios nunca son miembros de un engrama.

## Leer y limpiar

| Qué | HTTP | MCP |
| --- | --- | --- |
| Los engramas de un recuerdo, del más fuerte al más débil | `GET /v1/{ns}/engrams?node=` | `engrams` con `id` |
| Qué va con unos recuerdos | `POST /v1/{ns}/engrams/complete` `{nodes}` | `engrams` con `nodes` |
| Engramas debilitados, con menos de dos miembros vivos, o que se solapan | `GET /v1/{ns}/engrams/weak` | `maintain` (`engrams`) |
| Borrar uno | `DELETE /v1/{ns}/engrams/{id}` | `engram_dissolve` |

Los engramas son hiperaristas con la etiqueta `Engram` y miembros en el
rol `member`, así que GQ también los lee (`MATCH HYPEREDGE (e:Engram) …`),
y las exportaciones, la replicación y el registro de cambios los llevan.
Borrar un recuerdo lo separa de sus engramas (un engrama que se queda con
un miembro desaparece); fusionar dos recuerdos mueve su participación. Los
conteos de pares que no se usaron en una vida media se podan de a pocos
mientras se usan recuerdos.

## Ajustes

```toml
[engrams]
learn = false          # true: aprende de touch `together` y used_together
window = 8             # los conjuntos más grandes no cuentan
form_after = 4         # usos juntos que forman un engrama
rate = 0.2             # fuerza que suma una activación, hacia 1
half_life_days = 90    # la fuerza se reduce a la mitad sin uso
min_strength = 0.3     # recall no sigue engramas más débiles
max_per_memory = 12    # engramas por recuerdo como mucho (0: sin límite)
```

Cada uno se cambia por comando y el servidor lo lee al arrancar:

```sh
grafeno config set engrams.learn true
grafeno config set engrams.form_after 3
```

`GET /v1/settings` los muestra. `grafeno mcp` sobre un archivo de base de
datos propio no tiene archivo de ajustes: `--learn-engrams` (o
`GRAFENO_LEARN_ENGRAMS`) activa el aprendizaje; con `--url` decide el
`[engrams]` del servidor.
