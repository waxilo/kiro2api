# 单进程、零第三方依赖：Node 24 + 内置 node:sqlite，不需要 npm install。
# 构建上下文 = server/ 目录。
FROM node:24-alpine

ENV NODE_ENV=production
WORKDIR /app

COPY package.json ./
COPY src/ ./src/

# 数据卷挂载点：SQLite 库落在 /data/pool.sqlite（命名卷首次挂载继承这里的属主）。
RUN mkdir -p /data && chown -R node:node /data /app
USER node

ENV PORT=8787
ENV DB_PATH=/data/pool.sqlite
EXPOSE 8787

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
  CMD node -e "fetch('http://127.0.0.1:8787/healthz').then(r=>process.exit(r.ok?0:1)).catch(()=>process.exit(1))"

CMD ["node", "src/server.js"]
