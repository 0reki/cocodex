import { Spinner } from "@/ui/components/spinner";
import { Trash } from "lucide-react";
import { useCallback, useEffect, useState, type FormEvent } from "react";

import {
  CopyButton,
  EmptyState,
  ErrorState,
  InlineNotice,
  LoadingState,
  Modal,
  Tooltip,
} from "@/components/ui";
import { useResource } from "@/hooks/use-resource";
import { jsonBody } from "@/lib/api";
import { useAuth } from "@/lib/auth";
import { formatDate } from "@/lib/format";
import {
  loadOpenAIApiEndpoints,
  type OpenAIApiEndpoint,
} from "@/lib/runtime-config";
import type {
  ApiKey,
  ApiKeysResponse,
  CreatedApiKeyResponse,
} from "@/types/api";
import { Button } from "@/ui/components/button";
import { Input } from "@/ui/components/input";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/ui/components/table";
import { cn } from "@/ui/lib/utils";

const NAME_MAX_CHARS = 64;

function CreateKeyForm({
  onClose,
  onCreated,
}: {
  onClose: () => void;
  onCreated: (secret: string) => void;
}) {
  const { api } = useAuth();
  const [name, setName] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    setSubmitting(true);
    setError(null);
    try {
      const response = await api<CreatedApiKeyResponse>("/api/api-keys", {
        method: "POST",
        ...jsonBody({ name: name.trim() }),
      });
      onCreated(response.key.secret);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "创建失败");
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <form className="grid gap-4" onSubmit={(event) => void submit(event)}>
      {error ? <InlineNotice tone="error">{error}</InlineNotice> : null}
      <label className="grid gap-1.5 text-sm font-medium">
        <span>名称</span>
        <Input
          value={name}
          onChange={(event) => setName(event.target.value)}
          placeholder="例如：本地开发"
          maxLength={NAME_MAX_CHARS}
          autoComplete="off"
          autoFocus
        />
      </label>
      <footer className="flex justify-end gap-2 pt-4">
        <Button variant="outline" type="button" onClick={onClose}>
          取消
        </Button>
        <Button type="submit" disabled={submitting}>
          {submitting ? (
            <>
              <Spinner />
              <span className="sr-only">处理中</span>
            </>
          ) : (
            "创建"
          )}
        </Button>
      </footer>
    </form>
  );
}

function CreatedKey({
  secret,
  onClose,
}: {
  secret: string;
  onClose: () => void;
}) {
  return (
    <div className="grid gap-4">
      <InlineNotice>
        请现在复制并妥善保存。关闭后无法再次查看完整的
        Key，遗失只能吊销后重新创建。
      </InlineNotice>
      <div className="flex items-center gap-1 rounded-lg border bg-muted/40 px-3 py-2">
        <code className="min-w-0 flex-1 break-all text-xs">{secret}</code>
        <CopyButton value={secret} label="复制 API Key" />
      </div>
      <footer className="flex justify-end pt-4">
        <Button type="button" onClick={onClose}>
          我已保存
        </Button>
      </footer>
    </div>
  );
}

function CodeTabs({ codes }: { codes: Record<string, string> }) {
  const names = Object.keys(codes);
  const [active, setActive] = useState(names[0] ?? "");
  const code = codes[active] ?? "";

  return (
    <div className="overflow-hidden rounded-xl border bg-background">
      <div className="flex items-center justify-between border-b bg-muted/25 px-2">
        <div className="flex min-w-0 items-center">
          {names.map((name) => (
            <button
              key={name}
              type="button"
              onClick={() => setActive(name)}
              className={cn(
                "h-10 border-b-2 px-3 text-xs font-medium transition-colors",
                active === name
                  ? "border-foreground text-foreground"
                  : "border-transparent text-muted-foreground hover:text-foreground",
              )}
            >
              {name}
            </button>
          ))}
        </div>
        <CopyButton value={code} label="复制代码" />
      </div>
      <pre className="overflow-x-auto p-4 text-xs leading-6">
        <code>{code}</code>
      </pre>
    </div>
  );
}

function ApiDocs() {
  const [endpoints, setEndpoints] = useState<OpenAIApiEndpoint[]>([
    {
      id: "same-origin",
      label: "当前站点",
      baseUrl: window.location.origin,
    },
  ]);
  const [selectedEndpointId, setSelectedEndpointId] = useState("same-origin");

  useEffect(() => {
    const controller = new AbortController();
    void loadOpenAIApiEndpoints(controller.signal).then((loadedEndpoints) => {
      if (controller.signal.aborted) return;
      setEndpoints(loadedEndpoints);
      setSelectedEndpointId(loadedEndpoints[0]?.id ?? "same-origin");
    });
    return () => controller.abort();
  }, []);

  const selectedEndpoint =
    endpoints.find((endpoint) => endpoint.id === selectedEndpointId) ??
    endpoints[0];
  const baseUrl = `${selectedEndpoint?.baseUrl ?? window.location.origin}/v1`;
  const responsesPython = `from openai import OpenAI

client = OpenAI(base_url="${baseUrl}", api_key="<YOUR_API_KEY>")

response = client.responses.create(model="gpt-5.4", input="Hello!")
print(response.output_text)`;
  const responsesTs = `import OpenAI from "openai";

const client = new OpenAI({
  baseURL: "${baseUrl}",
  apiKey: "<YOUR_API_KEY>",
});

const stream = await client.responses.create({
  model: "gpt-5.4",
  input: "Hello!",
  stream: true,
});
for await (const event of stream) {
  if (event.type === "response.output_text.delta") {
    process.stdout.write(event.delta);
  }
}`;
  const responsesCurl = `curl ${baseUrl}/responses \\
  -H "Authorization: Bearer <YOUR_API_KEY>" \\
  -H "Content-Type: application/json" \\
  -d '{
    "model": "gpt-5.4",
    "input": "Hello!"
  }'`;
  const modelsCurl = `curl ${baseUrl}/models \\
  -H "Authorization: Bearer <YOUR_API_KEY>"`;
  const imagesCurl = `curl ${baseUrl}/images/generations \\
  -H "Authorization: Bearer <YOUR_API_KEY>" \\
  -H "Content-Type: application/json" \\
  -d '{ "model": "gpt-image-2", "prompt": "a neon fox" }'`;

  return (
    <section className="grid gap-4">
      <h2 className="text-lg font-semibold">API 使用方式</h2>
      <p className="text-sm text-muted-foreground">
        兼容 OpenAI Responses API：任意 OpenAI SDK 把 base URL
        指向下面的地址、API Key 填这里创建的 Key
        即可。服务端不存储对话：多轮对话请在 input 里带上完整历史，不支持
        previous_response_id 与 background。用量计入你的额度。
      </p>
      {endpoints.length > 1 ? (
        <div className="flex flex-wrap gap-2" aria-label="API 入口">
          {endpoints.map((endpoint) => (
            <Button
              key={endpoint.id}
              type="button"
              size="sm"
              variant={
                endpoint.id === selectedEndpointId ? "default" : "outline"
              }
              onClick={() => setSelectedEndpointId(endpoint.id)}
            >
              {endpoint.label}
            </Button>
          ))}
        </div>
      ) : null}
      <div className="flex flex-wrap items-center gap-1.5 text-sm">
        <span className="font-medium">Base URL:</span>
        <code className="rounded bg-muted px-1.5 py-0.5">{baseUrl}</code>
        <CopyButton value={baseUrl} />
      </div>
      <div className="grid gap-2">
        <h3 className="text-sm font-medium">Responses API</h3>
        <CodeTabs
          codes={{
            Python: responsesPython,
            TypeScript: responsesTs,
            HTTP: responsesCurl,
          }}
        />
      </div>
      <div className="grid gap-2">
        <h3 className="text-sm font-medium">模型列表与图像生成</h3>
        <CodeTabs codes={{ 模型列表: modelsCurl, 图像生成: imagesCurl }} />
      </div>
    </section>
  );
}

export function ApiKeysPage() {
  const { api } = useAuth();
  const [creating, setCreating] = useState(false);
  const [created, setCreated] = useState<string | null>(null);
  const [revokeTarget, setRevokeTarget] = useState<ApiKey | null>(null);
  const [revoking, setRevoking] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  const load = useCallback(
    (signal: AbortSignal) => api<ApiKeysResponse>("/api/api-keys", { signal }),
    [api],
  );
  const { data, error, loading, reload } = useResource(load);

  async function revoke(item: ApiKey) {
    setRevoking(true);
    setActionError(null);
    try {
      await api(`/api/api-keys/${item.id}`, { method: "DELETE" });
      await reload();
      setRevokeTarget(null);
    } catch (cause) {
      setActionError(cause instanceof Error ? cause.message : "吊销失败");
    } finally {
      setRevoking(false);
    }
  }

  return (
    <main className="flex w-full flex-col gap-6 px-3 py-3 sm:px-4 sm:py-4 lg:px-5">
      <section>
        <h1 className="text-2xl font-bold">API Keys</h1>
      </section>

      {actionError && !revokeTarget ? (
        <InlineNotice tone="error">{actionError}</InlineNotice>
      ) : null}
      {error && !data ? (
        <ErrorState message={error} retry={() => void reload()} />
      ) : null}
      {loading && !data ? <LoadingState label="正在读取 API Keys" /> : null}

      {data ? (
        <section className="bg-background">
          <div className="mb-3 flex items-center justify-end gap-2">
            <Button
              variant="outline"
              type="button"
              onClick={() => void reload()}
            >
              刷新
            </Button>
            <Button type="button" onClick={() => setCreating(true)}>
              新建 Key
            </Button>
          </div>
          <div className="overflow-x-auto rounded-lg border">
            {data.keys.length ? (
              <Table className="min-w-180">
                <TableHeader>
                  <TableRow>
                    <TableHead>名称</TableHead>
                    <TableHead>Key</TableHead>
                    <TableHead>创建时间</TableHead>
                    <TableHead>最近使用</TableHead>
                    <TableHead className="text-right">操作</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {data.keys.map((item) => (
                    <TableRow key={item.id}>
                      <TableCell className="font-medium">
                        {item.name || (
                          <span className="text-muted-foreground">未命名</span>
                        )}
                      </TableCell>
                      <TableCell>
                        <code className="rounded bg-muted px-1.5 py-0.5 text-xs">
                          {item.hint}
                        </code>
                      </TableCell>
                      <TableCell className="text-muted-foreground">
                        {formatDate(item.createdAt)}
                      </TableCell>
                      <TableCell className="text-muted-foreground">
                        {item.lastUsedAt ? formatDate(item.lastUsedAt) : "从未"}
                      </TableCell>
                      <TableCell>
                        <div className="flex justify-end">
                          <Tooltip content="吊销 API Key">
                            <Button
                              variant="ghost"
                              size="icon-sm"
                              type="button"
                              className="text-destructive hover:bg-destructive/10 hover:text-destructive"
                              onClick={() => {
                                setActionError(null);
                                setRevokeTarget(item);
                              }}
                              aria-label="吊销 API Key"
                            >
                              <Trash className="size-3.5" />
                            </Button>
                          </Tooltip>
                        </div>
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            ) : (
              <EmptyState />
            )}
          </div>
        </section>
      ) : null}

      <ApiDocs />

      {creating ? (
        <Modal title="新建 API Key" onClose={() => setCreating(false)}>
          <CreateKeyForm
            onClose={() => setCreating(false)}
            onCreated={(secret) => {
              setCreating(false);
              setCreated(secret);
              void reload();
            }}
          />
        </Modal>
      ) : null}

      {created ? (
        <Modal title="API Key 已创建" onClose={() => setCreated(null)}>
          <CreatedKey secret={created} onClose={() => setCreated(null)} />
        </Modal>
      ) : null}

      {revokeTarget ? (
        <Modal
          title="吊销 API Key"
          onClose={() => {
            if (!revoking) setRevokeTarget(null);
          }}
        >
          <div className="grid gap-4">
            {actionError ? (
              <InlineNotice tone="error">{actionError}</InlineNotice>
            ) : null}
            <p className="text-sm text-muted-foreground">
              确定吊销“{revokeTarget.name || revokeTarget.hint}
              ”吗？使用它的程序会立即失效，此操作不可逆。
            </p>
            <footer className="flex justify-end gap-2 pt-4">
              <Button
                variant="outline"
                type="button"
                disabled={revoking}
                onClick={() => setRevokeTarget(null)}
              >
                取消
              </Button>
              <Button
                variant="destructive"
                type="button"
                disabled={revoking}
                onClick={() => void revoke(revokeTarget)}
              >
                {revoking ? (
                  <>
                    <Spinner />
                    <span className="sr-only">处理中</span>
                  </>
                ) : (
                  "吊销"
                )}
              </Button>
            </footer>
          </div>
        </Modal>
      ) : null}
    </main>
  );
}
