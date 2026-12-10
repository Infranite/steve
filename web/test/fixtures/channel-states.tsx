import { StrictMode } from "react"
import { mountFixture } from "./mount"
import "../../src/index.css"
import ImPage from "../../src/channels/im"
import { SidebarProvider } from "../../src/components/ui/sidebar"
import { st } from "../../src/store"
/* one chat of your own account on the IM page (#706), you being party p_me: what is said under a message for each
 * handling and send state, and what stays quiet */
st.me = { user_id: "u_me", party_id: "p_me", name: "我" } as typeof st.me
void mountFixture(<StrictMode><SidebarProvider><main style={{ height: "100dvh", width: "100%", minWidth: 0 }}>
  <ImPage space="chan:sp_states" />
</main></SidebarProvider></StrictMode>)
