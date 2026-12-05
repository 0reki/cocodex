import { useCallback, useState, type FormEvent } from "react";

import { ErrorState, InlineNotice, LoadingState } from "@/components/ui";
import { useResource } from "@/hooks/use-resource";
import { jsonBody } from "@/lib/api";
import { useAuth } from "@/lib/auth";
import { formatDate } from "@/lib/format";
import type { CreditsResponse, PortalUser } from "@/types/api";
import { Button } from "@/ui/components/button";
import { Input } from "@/ui/components/input";
import { Spinner } from "@/ui/components/spinner";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/ui/components/table";

export function creditUsd(value: string | undefined) {
  return new Intl.NumberFormat("en-US", {
    style: "currency",
    currency: "USD",
    minimumFractionDigits: 2,
    maximumFractionDigits: 8,
  }).format(Number(value ?? "0"));
}

export function CreditWallet({
  owner,
  onGranted,
}: {
  owner?: PortalUser;
  onGranted?: () => void;
}) {
  const { api } = useAuth();
  const endpoint = owner ? `/api/users/${owner.id}/credits` : "/api/my-credits";
  const load = useCallback(
    (signal: AbortSignal) => api<CreditsResponse>(endpoint, { signal }),
    [api, endpoint],
  );
  const { data, loading, error, reload } = useResource(load);
  const [amount, setAmount] = useState("");
  const [expiresAt, setExpiresAt] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [submitError, setSubmitError] = useState<string | null>(null);

  async function grant(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const expiration = new Date(expiresAt);
    if (
      !Number.isFinite(expiration.getTime()) ||
      expiration.getTime() <= Date.now()
    ) {
      setSubmitError("请选择将来的到期时间");
      return;
    }
    setSubmitting(true);
    setSubmitError(null);
    try {
      await api(endpoint, {
        method: "POST",
        ...jsonBody({ amount, expiresAt: expiration.toISOString() }),
      });
      setAmount("");
      setExpiresAt("");
      await reload();
      onGranted?.();
    } catch (cause) {
      setSubmitError(cause instanceof Error ? cause.message : "发放失败");
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <section className="grid gap-4">
      <div className="flex items-center justify-between gap-2">
        <h2 className="font-semibold">Credit</h2>
        <Button
          variant="ghost"
          type="button"
          disabled={loading}
          onClick={() => void reload()}
        >
          刷新
        </Button>
      </div>
      <p className="text-sm text-muted-foreground">
        周额度用完后自动使用 Credit；周额度恢复后优先使用周额度。Credit
        按美元计价，先使用较早到期的余额。
      </p>
      {error ? (
        <ErrorState message={error} retry={() => void reload()} />
      ) : null}
      {loading && !data ? <LoadingState label="正在读取 Credit" /> : null}
      {data ? (
        <>
          <div className="grid grid-cols-2 gap-4 text-sm sm:grid-cols-3">
            <div>
              <div className="text-muted-foreground">可用余额</div>
              <div className="mt-1 text-lg font-semibold">
                {creditUsd(data.credits.available)}
              </div>
            </div>
            <div>
              <div className="text-muted-foreground">累计扣费</div>
              <div className="mt-1 text-lg font-semibold">
                {creditUsd(data.credits.spent)}
              </div>
            </div>
            <div>
              <div className="text-muted-foreground">最近到期</div>
              <div className="mt-1">
                {data.credits.nextExpiresAt
                  ? formatDate(data.credits.nextExpiresAt)
                  : "—"}
              </div>
            </div>
          </div>
          {Number(data.credits.debt) > 0 ? (
            <InlineNotice tone="error">
              已完成请求产生 {creditUsd(data.credits.debt)}{" "}
              待抵扣费用，将先从可用 Credit 中抵扣。
            </InlineNotice>
          ) : null}
          {data.grants.length ? (
            <div className="max-h-64 overflow-auto rounded-lg border">
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>发放金额</TableHead>
                    <TableHead>剩余</TableHead>
                    <TableHead>到期时间</TableHead>
                    <TableHead>状态</TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {data.grants.map((grant) => (
                    <TableRow key={grant.id}>
                      <TableCell>{creditUsd(grant.amount)}</TableCell>
                      <TableCell>{creditUsd(grant.remaining)}</TableCell>
                      <TableCell>{formatDate(grant.expiresAt)}</TableCell>
                      <TableCell>
                        {grant.expired
                          ? "已到期"
                          : Number(grant.remaining) === 0
                            ? "已用完"
                            : "可用"}
                      </TableCell>
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </div>
          ) : (
            <p className="text-sm text-muted-foreground">尚未发放 Credit</p>
          )}
          {data.charges.length ? (
            <details className="text-sm">
              <summary className="cursor-pointer text-muted-foreground">
                最近扣费记录
              </summary>
              <div className="mt-3 max-h-48 overflow-auto rounded-lg border">
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>时间</TableHead>
                      <TableHead>扣费</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {data.charges.map((charge) => (
                      <TableRow key={charge.settlementId}>
                        <TableCell>{formatDate(charge.requestTime)}</TableCell>
                        <TableCell>{creditUsd(charge.amount)}</TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              </div>
            </details>
          ) : null}
        </>
      ) : null}
      {owner ? (
        <form
          className="grid gap-4 border-t pt-4"
          onSubmit={(event) => void grant(event)}
        >
          <h3 className="text-sm font-medium">发放 Credit</h3>
          {submitError ? (
            <InlineNotice tone="error">{submitError}</InlineNotice>
          ) : null}
          <label className="grid gap-1.5 text-sm">
            <span>金额（USD）</span>
            <Input
              type="number"
              inputMode="decimal"
              min="0.00000001"
              max="999999999999"
              step="0.00000001"
              value={amount}
              onChange={(event) => setAmount(event.target.value)}
              placeholder="例如 10.00"
              required
            />
          </label>
          <label className="grid gap-1.5 text-sm">
            <span>到期时间（本地时区）</span>
            <Input
              type="datetime-local"
              value={expiresAt}
              onChange={(event) => setExpiresAt(event.target.value)}
              required
            />
          </label>
          <div className="flex justify-end">
            <Button type="submit" disabled={submitting || loading}>
              {submitting ? <Spinner /> : null}发放
            </Button>
          </div>
        </form>
      ) : null}
    </section>
  );
}
