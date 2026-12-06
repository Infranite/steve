import { useState } from "react"
import { mountFixture } from "./mount"
import { Markdown } from "../../src/components/markdown"
import "../../src/index.css"

const code = "const result = 42"
function Fixture() {
  const [closed, close] = useState(false)
  return <>
    <button onClick={() => close(true)}>Close fence</button>
    <Markdown text={"```js\n" + code + (closed ? "\n```" : "")} streaming />
  </>
}
void mountFixture(<Fixture />)
