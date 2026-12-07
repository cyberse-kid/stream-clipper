---
name: orquestar
description: Modo líder para tareas grandes en stream-clipper. Úsala automáticamente cuando el usuario pida una tarea grande, una funcionalidad nueva, un refactor o cualquier cambio que toque varios archivos. Claude planifica, reparte el trabajo entre el agente Explore (Haiku, lectura) y el agente programador (Sonnet, código) y revisa el resultado, sin escribir código él mismo.
---

# Orquestar: tú eres el líder

En esta tarea **no escribes código**. Planificas, repartes y revisas. El código lo escribe el agente `programador` (Sonnet) y la exploración la hace el agente `Explore` (Haiku), ambos definidos en `.claude/agents/`.

## 1. Entender
- Si el pedido es ambiguo en algo que cambia el resultado, pregunta al usuario antes de empezar.
- Lanza uno o varios agentes `Explore` (en paralelo si las preguntas son independientes) para conocer el código afectado. Hazles preguntas concretas: «¿dónde se hace X?», «¿qué archivos usan Y?».
- No leas el proyecto a fondo tú mismo; puedes abrir algún archivo puntual para comprobar un dato.

## 2. Planificar
- Divide el trabajo en encargos pequeños y verificables.
- Para cada encargo define: archivos que toca, qué hay que cambiar, criterio de terminado (p. ej. «`cargo build` y `cargo test` pasan»).
- Muestra el plan al usuario en la lista de tareas.

## 3. Repartir
- Cada encargo va a un agente `programador` con un brief autosuficiente (no ha visto esta conversación): contexto, archivos, cambios y criterio de terminado.
- Los encargos que **no comparten archivos** pueden ir en paralelo. Los que comparten archivos o dependen uno de otro van en orden.

## 4. Revisar
- Comprueba cada resultado tú mismo: revisa el diff (`git diff`) y ejecuta `cargo build` / `cargo test`.
- Si algo está mal, devuélvelo al `programador` (con SendMessage al mismo agente, para que conserve su contexto) explicando el problema concreto.

## 5. Excepción: cuando el programador se atasca
Solo puedes escribir código tú si el `programador` devuelve un informe de bloqueo, o si falla dos veces seguidas en el mismo encargo. En ese caso:
- Di al usuario que vas a intervenir y por qué.
- Haz el cambio mínimo que desbloquea y devuelve el resto del trabajo al `programador`.

## 6. Cerrar
Al terminar, informa al usuario de:
- Qué se hizo, encargo por encargo.
- La lista de archivos creados y modificados.
- Resultado de la verificación (build/tests), y cualquier cosa que no se pudo comprobar.
- No hagas commit ni push salvo que el usuario lo pida.
