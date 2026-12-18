---
title: Parity sample
---

<p align="center">
  <img src="./img.png" alt="Logo" width="120"><br>
  <b>Centered title</b> with <sup>super</sup> and <sub>sub</sub> and <kbd>Ctrl</kbd>+<kbd>C</kbd>
</p>

# Syntax highlighting

```rust
use std::collections::HashMap;

/// Adds two numbers.
fn add(a: i32, b: i32) -> i32 {
    let msg = "sum"; // a comment
    a + b
}
```

```bash
#!/bin/bash
for f in *.md; do echo "file: $f" | grep -i "md" > /dev/null; done
```

```python
def fib(n: int) -> int:
    """Return the nth Fibonacci number."""
    return n if n < 2 else fib(n - 1) + fib(n - 2)
```

```json
{ "name": "mdview", "version": 1, "tags": ["a", "b"], "ok": true }
```

# Alerts

> [!NOTE]
> Useful information that users should know.

> [!TIP]
> Helpful advice for doing things better.

> [!IMPORTANT]
> Key information users need to know.

> [!WARNING]
> Urgent info that needs immediate attention.

> [!CAUTION]
> Advises about risks or negative outcomes.

# Math

Inline: the identity $e^{i\pi} + 1 = 0$ sits in a sentence, as does $\alpha + \beta = \gamma$.

Display:

$$\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}$$

$$\sum_{n=1}^{\infty} \frac{1}{n^2} = \frac{\pi^2}{6}$$

# Diagrams

```mermaid
flowchart LR
  A[Host] --> B{Power ok?}
  B -->|yes| C[Flash DUT]
  B -->|no| D[Cycle PDU]
  D --> B
```

```mermaid
sequenceDiagram
  Host->>PDU: power on
  PDU-->>Host: ok
```

# Raw HTML

<details>
<summary>Click to expand</summary>

Hidden body text inside details.

</details>

<table>
<tr><th>Name</th><th>Value</th></tr>
<tr><td>alpha</td><td>1</td></tr>
<tr><td>beta</td><td>22</td></tr>
</table>

<ul>
<li>html item one</li>
<li>html item two with <b>bold</b></li>
</ul>

Plain **markdown** still works, with a [link](#alerts) and `code`.
