/* Project <-> Node binding API client, scoped to the active workspace/Hub. */
import { modReq, type ModuleScope } from "@/api"
import type {
  ProjectNodeBinding,
  ProjectNodeBindingsResponse,
  PruneProjectNodeBindingsResponse,
  UpsertProjectNodeBindingRequest,
} from "@/gen"

export const projectNodesApi = {
  list: (projectId: string, scope?: ModuleScope, signal?: AbortSignal) =>
    modReq<ProjectNodeBindingsResponse>(
      "GET",
      `/projects/${encodeURIComponent(projectId)}/nodes`,
      undefined,
      signal,
      scope,
    ),
  bind: (
    projectId: string,
    nodeId: string,
    body: UpsertProjectNodeBindingRequest,
    scope?: ModuleScope,
  ) =>
    modReq<ProjectNodeBinding>(
      "PUT",
      `/projects/${encodeURIComponent(projectId)}/nodes/${encodeURIComponent(nodeId)}`,
      body,
      undefined,
      scope,
    ),
  verify: (projectId: string, nodeId: string, scope?: ModuleScope) =>
    modReq<ProjectNodeBinding>(
      "POST",
      `/projects/${encodeURIComponent(projectId)}/nodes/${encodeURIComponent(nodeId)}/verify`,
      {},
      undefined,
      scope,
    ),
  unbind: (projectId: string, nodeId: string, scope?: ModuleScope) =>
    modReq<{ ok: boolean }>(
      "DELETE",
      `/projects/${encodeURIComponent(projectId)}/nodes/${encodeURIComponent(nodeId)}`,
      undefined,
      undefined,
      scope,
    ),
  prune: (projectId: string, scope?: ModuleScope) =>
    modReq<PruneProjectNodeBindingsResponse>(
      "POST",
      `/projects/${encodeURIComponent(projectId)}/nodes/prune`,
      {},
      undefined,
      scope,
    ),
}
