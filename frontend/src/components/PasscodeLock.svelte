<script lang="ts">
  import { ApiError } from '../lib/api';

  interface Props {
    onSubmit: (passcode: string) => Promise<void>;
  }

  let { onSubmit }: Props = $props();

  let passcode = $state('');
  let submitting = $state(false);
  let errorMessage = $state<string | null>(null);

  function formatRetryMessage(retryAfterSeconds: number | null): string {
    if (retryAfterSeconds !== null && retryAfterSeconds > 0) {
      if (retryAfterSeconds >= 60) {
        const minutes = Math.ceil(retryAfterSeconds / 60);
        return `試行回数が上限に達しました。約${minutes}分後に再度お試しください。`;
      }
      return `試行回数が上限に達しました。約${retryAfterSeconds}秒後に再度お試しください。`;
    }
    return '試行回数が上限に達しました。しばらく時間をおいて再度お試しください。';
  }

  async function handleSubmit(event: SubmitEvent): Promise<void> {
    event.preventDefault();
    if (submitting || passcode.length === 0) return;

    submitting = true;
    errorMessage = null;
    try {
      await onSubmit(passcode);
      passcode = '';
    } catch (err) {
      if (err instanceof ApiError) {
        if (err.status === 401) {
          errorMessage = 'パスコードが正しくありません。';
        } else if (err.status === 429) {
          errorMessage = formatRetryMessage(err.retryAfterSeconds);
        } else {
          errorMessage = '認証に失敗しました。時間をおいて再度お試しください。';
        }
      } else {
        errorMessage = 'サーバーに接続できませんでした。通信環境を確認して再度お試しください。';
      }
    } finally {
      submitting = false;
    }
  }
</script>

<main class="lock-screen">
  <section class="lock-card" aria-labelledby="lock-title">
    <div class="lock-emblem" aria-hidden="true">
      <svg
        viewBox="0 0 24 24"
        width="26"
        height="26"
        fill="none"
        stroke="currentColor"
        stroke-width="1.9"
        stroke-linecap="round"
        stroke-linejoin="round"
      >
        <rect x="4" y="11" width="16" height="10" rx="2.5" />
        <path d="M8 11V7.5a4 4 0 0 1 8 0V11" />
        <circle cx="12" cy="16" r="1.2" fill="currentColor" stroke="none" />
      </svg>
    </div>

    <h1 id="lock-title" class="lock-title">Magician</h1>
    <p class="lock-subtitle">パスコードを入力して開く</p>

    <form class="lock-form" onsubmit={handleSubmit}>
      <label class="sr-only" for="magician-passcode">パスコード</label>
      <input
        id="magician-passcode"
        type="password"
        class="lock-input"
        autocomplete="current-password"
        placeholder="パスコードを入力"
        aria-invalid={errorMessage ? 'true' : undefined}
        aria-describedby={errorMessage ? 'magician-passcode-error' : undefined}
        bind:value={passcode}
        oninput={() => {
          if (errorMessage) errorMessage = null;
        }}
        disabled={submitting}
        required
      />

      {#if errorMessage}
        <p id="magician-passcode-error" class="form-error lock-error" role="alert">
          {errorMessage}
        </p>
      {/if}

      <button
        type="submit"
        class="accent-btn lock-submit-btn"
        disabled={submitting || passcode.length === 0}
      >
        {submitting ? '確認中...' : '開く'}
      </button>
    </form>
  </section>
</main>
