// 请求边界：把业务层的未捕获异常收成 500 JSON。一个未捕获的 throw 会让客户端只看到
// 一段错误页或半截响应 —— 客户端会把它误判成「网络不通」，继续用本地凭证。
import { handle } from './pool.js';

export default {
  async fetch(request, env) {
    try {
      return await handle(request, env);
    } catch (err) {
      const message = String((err && err.message) || err);
      console.error('kiro2api-pool 未捕获异常：', message);
      return new Response(JSON.stringify({ error: 'internal', message }), {
        status: 500,
        headers: { 'content-type': 'application/json; charset=utf-8' },
      });
    }
  },
};
