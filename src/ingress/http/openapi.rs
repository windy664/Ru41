use super::{CreateTask, TaskDto, TaskSummaryDto};
use serde_json::{Value, json};

pub(super) fn openapi_spec() -> Value {
    let err = json!({
        "type": "object",
        "required": ["error"],
        "properties": {
            "error": {
                "type": "object",
                "required": ["code", "message", "retryable"],
                "properties": {
                    "code": {"type": "string"},
                    "message": {"type": "string"},
                    "retryable": {"type": "boolean"}
                }
            }
        }
    });
    let task_array =
        json!({"type": "array", "items": {"$ref": "#/components/schemas/TaskSummary"}});
    let mut spec = json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Ru41 API",
            "version": "0.3.0",
            "description": "Ru41 个人自动化底座的 HTTP API。与 CLI、QQ 网关共用同一套应用服务与存储；任务由独立 worker 进程执行。"
        },
        "servers": [{"url": "/api/v1"}],
        "security": [{"bearerAuth": []}],
        "components": {
            "securitySchemes": {"bearerAuth": {"type": "http", "scheme": "bearer",
                "description": "环境变量 RU41_API_TOKEN 或配置 [api].token（至少 24 字节）"}},
            "schemas": {
                "Error": err,
                "Task": component_schema::<TaskDto>(),
                "TaskSummary": component_schema::<TaskSummaryDto>(),
                "TaskStatus": component_schema::<crate::domain::TaskStatus>(),
                "CreateTaskRequest": component_schema::<CreateTask>(),
                "Backend": component_schema::<crate::ports::agent::BackendDescriptor>(),
                "Record": component_schema::<crate::domain::records::Document>(),
                "Interaction": component_schema::<crate::domain::records::Interaction>(),
                "DomainEvent": component_schema::<crate::domain::events::DomainEvent>(),
                "ConsumerState": component_schema::<crate::domain::consumers::ConsumerState>(),
                "TodoItem": component_schema::<crate::domain::todo::TodoItem>(),
                "TodoOverview": component_schema::<crate::domain::todo::TodoOverview>(),
                "CreateTodoRequest": component_schema::<super::todos::CreateTodo>(),
                "PostponeTodoRequest": component_schema::<super::todos::PostponeTodo>(),
                "RenameTodoRequest": component_schema::<super::todos::RenameTodo>(),
                "EditTodoRequest": component_schema::<super::todos::EditTodo>(),
                "EventItem": component_schema::<crate::domain::schedule::EventItem>(),
                "EventOccurrence": component_schema::<crate::domain::schedule::EventOccurrence>(),
                "CreateEventRequest": component_schema::<super::calendar::CreateEvent>(),
                "CloudEvent": component_schema::<crate::app::calendar_cloud::CloudEvent>(),
                "CreateCloudEventRequest": component_schema::<super::calendar_cloud::CreateCloudEvent>(),
                "ChatGroup": component_schema::<crate::adapters::chaoxing::group::ChatGroup>(),
                "GroupMember": component_schema::<crate::adapters::chaoxing::group::GroupMember>(),
                "CreatedGroup": component_schema::<crate::adapters::chaoxing::group::CreatedGroup>(),
                "ChatMessage": component_schema::<crate::adapters::chaoxing::group::ChatMessage>(),
                "CreateGroupRequest": component_schema::<super::chaoxing_groups::CreateGroup>(),
                "RenameGroupRequest": component_schema::<super::chaoxing_groups::RenameGroup>(),
                "AddMembersRequest": component_schema::<super::chaoxing_groups::AddMembers>(),
                "RemoveMemberRequest": component_schema::<super::chaoxing_groups::RemoveMember>(),
                "SendTextRequest": component_schema::<super::chaoxing_groups::SendText>(),
                "MessagePlatform": component_schema::<crate::ports::messaging::MessagePlatform>(),
                "MessagePerson": component_schema::<crate::ports::messaging::MessagePerson>(),
                "MessagingCapabilities": component_schema::<crate::ports::messaging::MessagingCapabilities>(),
                "Conversation": component_schema::<crate::ports::messaging::Conversation>(),
                "ConversationMember": component_schema::<crate::ports::messaging::ConversationMember>(),
                "ConversationMessage": component_schema::<crate::ports::messaging::ConversationMessage>(),
                "HistoryPage": component_schema::<crate::ports::messaging::HistoryPage>(),
                "CreateConversationRequest": component_schema::<super::messages::CreateConversation>(),
                "RenameConversationRequest": component_schema::<super::messages::RenameConversation>(),
                "MessageAddMembersRequest": component_schema::<super::messages::AddMembers>(),
                "MessageRemoveMemberRequest": component_schema::<super::messages::RemoveMember>(),
                "MessageSendTextRequest": component_schema::<super::messages::SendText>(),
                "KnowledgeHit": component_schema::<crate::app::knowledge::KnowledgeHit>()
            }
        },
        "paths": {
            "/tasks": {
                "get": {"summary": "列出最近任务", "parameters": [
                    {"name": "limit", "in": "query", "schema": {"type": "integer", "default": 20, "minimum": 1, "maximum": 1000}}],
                    "responses": {"200": {"description": "任务列表（id 降序）", "content": {"application/json": {"schema": task_array}}}}},
                "post": {"summary": "提交任务（幂等）",
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/CreateTaskRequest"}}}},
                    "responses": {"201": {"description": "已创建", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Task"}}}},
                                  "200": {"description": "幂等命中既有任务", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Task"}}}},
                                  "400": {"description": "输入或底座非法"}, "401": {"description": "未认证"}}}
            },
            "/tasks/{id}": {
                "get": {"summary": "查询单个任务",
                    "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "integer", "format": "int64"}}],
                    "responses": {"200": {"description": "任务", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Task"}}}},
                                  "404": {"description": "不存在"}, "401": {"description": "未认证"}}}
            },
            "/tasks/{id}/stream": {
                "get": {"summary": "按任务的运行事件流（run.delta / run.thinking / run.tool）",
                    "parameters": [
                        {"name":"id","in":"path","required":true,"schema":{"type":"integer","format":"int64"}},
                        {"name":"after","in":"query","schema":{"type":"integer","format":"int64","minimum":0,"default":0}},
                        {"name":"Last-Event-ID","in":"header","schema":{"type":"string","pattern":"^[0-9]+$"}}
                    ],
                    "responses": {"200":{"description":"text/event-stream；SSE id 是该任务的 seq，data 为 RunEvent JSON（含 payload）"},"404":{"description":"任务不存在"},"503":{"description":"运行流未配置"}}}
            },
            "/tasks/{id}/cancel": {
                "post": {"summary": "取消任务（重复取消安全）",
                    "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "integer", "format": "int64"}}],
                    "responses": {"200": {"description": "取消后的任务", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Task"}}}}, "401": {"description": "未认证"}}}
            },
            "/tasks/{id}/retry": {
                "post": {"summary": "手动重试失败任务（追加三次预算）",
                    "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "integer", "format": "int64"}}],
                    "responses": {"200": {"description": "重试后的任务", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Task"}}}}, "401": {"description": "未认证"}}}
            },
            "/backends": {
                "get": {"summary": "已注册的 Agent 底座及能力",
                    "responses": {"200": {"description": "底座列表", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/Backend"}}}}}, "401": {"description": "未认证"}}}
            },
            "/runs": {
                "get": {"summary": "最近的 AgentRun 记录",
                    "responses": {"200": {"description": "运行记录", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/Record"}}}}}, "401": {"description": "未认证"}}}
            },
            "/interactions": {
                "get": {"summary": "交互请求记录（含 pending 待回复）",
                    "responses": {"200": {"description": "交互列表", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/Record"}}}}}, "401": {"description": "未认证"}}}
            },
            "/interactions/{id}/reply": {
                "post": {"summary": "回复交互请求（审批决定等）",
                    "description": "回复必须是该交互 options 之一；请求过期、已回答、运行不活跃时返回 409。",
                    "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"description": "交互允许的选项之一，如 {\"decision\":\"accept\"}"}}}},
                    "responses": {"200": {"description": "已记录", "content": {"application/json": {"schema": {"type": "object"}}}}, "409": {"description": "无效或过期的交互"}, "401": {"description": "未认证"}}}
            },
            "/todos": {
                "get": {"summary": "待办列表", "parameters": [
                    {"name": "view", "in": "query", "schema": {"type": "string", "enum": ["today", "recent", "long_term", "overdue", "inbox", "completed", "all"], "default": "all", "description": "completed 只返回已完成，按完成时间倒序（配 limit 取最近 N 条）；all 含已完成/已取消但未完成优先占配额"}},
                    {"name": "limit", "in": "query", "schema": {"type": "integer", "default": 100, "minimum": 1, "maximum": 500}}],
                    "responses": {"200": {"description": "待办列表", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/TodoItem"}}}}}}},
                "post": {"summary": "新建待办",
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/CreateTodoRequest"}}}},
                    "responses": {"201": {"description": "已创建", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/TodoItem"}}}},
                                  "400": {"description": "输入非法"}}}},
            "/todos/overview": {
                "get": {"summary": "待办总览（今日/逾期/近期/长期/收件箱）", "parameters": [
                    {"name": "limit", "in": "query", "schema": {"type": "integer", "default": 100, "minimum": 1, "maximum": 500}}],
                    "responses": {"200": {"description": "总览", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/TodoOverview"}}}}}}},
            "/todos/{id}": {
                "get": {"summary": "单条待办", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "待办", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/TodoItem"}}}}, "404": {"description": "不存在"}}},
                "patch": {"summary": "部分更新待办（due_at/remind_at 传 null 清空）", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/EditTodoRequest"}}}},
                    "responses": {"200": {"description": "已更新", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/TodoItem"}}}}, "400": {"description": "输入非法/不存在"}}}
            },
            "/todos/{id}/complete": {
                "post": {"summary": "完成待办", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "已更新", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/TodoItem"}}}}, "400": {"description": "不存在或状态不允许"}}}},
            "/todos/{id}/cancel": {
                "post": {"summary": "取消待办", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "已更新", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/TodoItem"}}}}, "400": {"description": "不存在或状态不允许"}}}},
            "/todos/{id}/restore": {
                "post": {"summary": "恢复待办", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "已更新", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/TodoItem"}}}}, "400": {"description": "不存在或状态不允许"}}}},
            "/todos/{id}/postpone": {
                "post": {"summary": "推迟待办", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/PostponeTodoRequest"}}}},
                    "responses": {"200": {"description": "已更新", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/TodoItem"}}}}, "400": {"description": "时间无法解析"}}}},
            "/todos/{id}/rename": {
                "post": {"summary": "重命名待办", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/RenameTodoRequest"}}}},
                    "responses": {"200": {"description": "已更新", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/TodoItem"}}}}, "400": {"description": "标题非法"}}}},
            "/calendar": {
                "get": {"summary": "日程（未来 N 天，或 from/to 区间）", "parameters": [
                    {"name": "days", "in": "query", "schema": {"type": "integer", "default": 7, "minimum": 1, "maximum": 365}},
                    {"name": "from", "in": "query", "schema": {"type": "integer", "format": "int64", "description": "Unix 秒，左闭；与 to 同时给时忽略 days"}},
                    {"name": "to", "in": "query", "schema": {"type": "integer", "format": "int64", "description": "Unix 秒，右开；必须大于 from"}},
                    {"name": "limit", "in": "query", "schema": {"type": "integer", "default": 100, "minimum": 1, "maximum": 500}}],
                    "responses": {"200": {"description": "发生列表", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/EventOccurrence"}}}}}}},
                "post": {"summary": "新建日程",
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/CreateEventRequest"}}}},
                    "responses": {"201": {"description": "已创建", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/EventItem"}}}}, "400": {"description": "输入非法"}}}},
            "/calendar/today": {
                "get": {"summary": "今日日程",
                    "responses": {"200": {"description": "今日发生", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/EventOccurrence"}}}}}}}},
            "/calendar/conflicts": {
                "get": {"summary": "占用冲突检测", "parameters": [
                    {"name": "start", "in": "query", "required": true, "schema": {"type": "integer"}},
                    {"name": "end", "in": "query", "required": true, "schema": {"type": "integer"}}],
                    "responses": {"200": {"description": "冲突发生", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/EventOccurrence"}}}}}}}},
            "/calendar/{id}/cancel": {
                "post": {"summary": "取消日程", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "已更新", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/EventItem"}}}}, "400": {"description": "不存在或已取消"}}}},
            "/calendar/cloud": {
                "get": {"summary": "学习通云端日程（未配置时 503）", "parameters": [
                    {"name": "days", "in": "query", "schema": {"type": "integer", "default": 7, "minimum": 1, "maximum": 365}},
                    {"name": "year", "in": "query", "schema": {"type": "integer"}},
                    {"name": "month", "in": "query", "schema": {"type": "integer", "minimum": 1, "maximum": 12}},
                    {"name": "limit", "in": "query", "schema": {"type": "integer", "default": 200, "minimum": 1, "maximum": 500}}],
                    "responses": {"200": {"description": "云端日程", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/CloudEvent"}}}}}, "503": {"description": "未配置学习通凭证"}}},
                "post": {"summary": "新建学习通云端日程（未配置时 503）",
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/CreateCloudEventRequest"}}}},
                    "responses": {"201": {"description": "已创建", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/CloudEvent"}}}}, "400": {"description": "输入非法"}, "503": {"description": "未配置学习通凭证"}}}},
            "/calendar/cloud/{id}/cancel": {
                "post": {"summary": "删除学习通云端日程", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "已删除"}, "400": {"description": "删除失败"}, "503": {"description": "未配置学习通凭证"}}}},
            "/chaoxing/groups": {
                "get": {"summary": "学习通群列表（课程群 + 自建群）",
                    "responses": {"200": {"description": "群列表", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/ChatGroup"}}}}}, "503": {"description": "未配置学习通凭证"}}},
                "post": {"summary": "新建学习通群聊",
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/CreateGroupRequest"}}}},
                    "responses": {"201": {"description": "已创建", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/CreatedGroup"}}}}, "400": {"description": "输入非法"}, "503": {"description": "未配置学习通凭证"}}}},
            "/chaoxing/groups/{id}/members": {
                "get": {"summary": "学习通群成员（id 用 Chaoxing 32 位群 id）", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "成员列表", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/GroupMember"}}}}}, "400": {"description": "群 id 非法"}, "503": {"description": "未配置学习通凭证"}}}},
            "/chaoxing/groups/{id}/rename": {
                "post": {"summary": "改群名（id 用建群返回的 Easemob 数字 id）", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/RenameGroupRequest"}}}},
                    "responses": {"200": {"description": "已改名"}, "400": {"description": "改名失败"}, "503": {"description": "未配置学习通凭证"}}}},
            "/chaoxing/groups/{id}/history": {
                "get": {"summary": "学习通群历史消息（id 用 Easemob 数字 id）", "parameters": [
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "days", "in": "query", "schema": {"type": "integer", "default": 90, "minimum": 1, "maximum": 180}},
                    {"name": "limit", "in": "query", "schema": {"type": "integer", "default": 100, "minimum": 1, "maximum": 500}}],
                    "responses": {"200": {"description": "文本消息", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/ChatMessage"}}}}}, "503": {"description": "未配置学习通凭证"}}}},
            "/chaoxing/groups/{id}/dissolve": {
                "post": {"summary": "解散群聊（仅自建群；id 用 Easemob 数字 id）", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "已解散"}, "400": {"description": "解散失败"}, "503": {"description": "未配置学习通凭证"}}}},
            "/chaoxing/groups/{id}/messages": {
                "post": {"summary": "发群文本消息（id 用 Easemob 数字 id）", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/SendTextRequest"}}}},
                    "responses": {"200": {"description": "已发送", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/ChatMessage"}}}}, "400": {"description": "发送失败"}, "503": {"description": "未配置学习通凭证"}}}},
            "/chaoxing/groups/{id}/messages/{message_id}/recall": {
                "post": {"summary": "撤回群消息（message_id 用历史接口返回的 id）", "parameters": [
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "message_id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "已撤回"}, "400": {"description": "撤回失败"}, "503": {"description": "未配置学习通凭证"}}}},
            "/chaoxing/groups/{id}/members/add": {
                "post": {"summary": "邀请成员（未做生产测试）", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/AddMembersRequest"}}}},
                    "responses": {"200": {"description": "已邀请"}, "400": {"description": "邀请失败"}, "503": {"description": "未配置学习通凭证"}}}},
            "/chaoxing/groups/{id}/members/remove": {
                "post": {"summary": "移除成员（未做生产测试）", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/RemoveMemberRequest"}}}},
                    "responses": {"200": {"description": "已移除"}, "400": {"description": "移除失败"}, "503": {"description": "未配置学习通凭证"}}}},
            "/messages/avatar": {
                "get": {"summary": "学习通头像代理（必须带 Referer 的 CDN）", "parameters": [
                    {"name": "url", "in": "query", "required": true, "schema": {"type": "string", "description": "原始头像 URL（urlencoded）"}}],
                    "responses": {"200": {"description": "图片字节", "content": {"image/jpeg": {}}}, "400": {"description": "URL 非法或域名不在白名单"}, "502": {"description": "上游失败"}}}},
            "/messages/media/{id}": {
                "get": {"summary": "附件下载（不透明 media id，服务端带凭证访问上游）", "parameters": [
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string", "description": "history 里 media.id（m_ 开头）"}}],
                    "responses": {"200": {"description": "附件字节（Content-Type 已归一化）"}, "404": {"description": "id 未知或过期，重拉 history"}, "502": {"description": "上游下载失败"}}}},
            "/messages/people": {
                "get": {"summary": "统一找人（id/真名/微信昵称/email 多轴）", "parameters": [
                    {"name": "q", "in": "query", "required": false, "schema": {"type": "string", "description": "关键词；空=全量"}},
                    {"name": "platform", "in": "query", "required": false, "schema": {"type": "string", "description": "可选平台过滤"}}],
                    "responses": {"200": {"description": "匹配的人（按匹配秩排序）", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/MessagePerson"}}}}}, "404": {"description": "未知 platform"}}}},
            "/messages/platforms": {
                "get": {"summary": "统一消息平台列表与能力",
                    "responses": {"200": {"description": "平台列表", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/MessagePlatform"}}}}}}}},
            "/messages/{platform}/conversations": {
                "get": {"summary": "会话列表", "parameters": [{"name": "platform", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "会话列表", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/Conversation"}}}}}, "404": {"description": "未知平台"}}},
                "post": {"summary": "新建会话", "parameters": [{"name": "platform", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/CreateConversationRequest"}}}},
                    "responses": {"201": {"description": "已创建", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Conversation"}}}}, "400": {"description": "不支持或失败"}, "404": {"description": "未知平台"}}}},
            "/messages/{platform}/conversations/{id}/members": {
                "get": {"summary": "会话成员", "parameters": [
                    {"name": "platform", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "成员列表", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/ConversationMember"}}}}}, "404": {"description": "未知平台"}}}},
            "/messages/{platform}/conversations/{id}/history": {
                "get": {"summary": "会话历史消息（TG 式分页）", "parameters": [
                    {"name": "platform", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "days", "in": "query", "schema": {"type": "integer", "default": 90, "minimum": 1, "maximum": 180}},
                    {"name": "limit", "in": "query", "schema": {"type": "integer", "default": 50, "minimum": 1, "maximum": 100}},
                    {"name": "before_id", "in": "query", "schema": {"type": "string"}, "description": "只要比这条更旧的消息；上翻时传上一页的 next_before_id"}],
                    "responses": {"200": {"description": "分页历史（messages 时间升序）", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/HistoryPage"}}}}, "400": {"description": "不支持或失败"}, "404": {"description": "未知平台"}}}},
            "/messages/{platform}/conversations/{id}/messages": {
                "post": {"summary": "发送文本消息", "parameters": [
                    {"name": "platform", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/MessageSendTextRequest"}}}},
                    "responses": {"200": {"description": "已发送", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/ConversationMessage"}}}}, "400": {"description": "不支持或失败"}, "404": {"description": "未知平台"}}}},
            "/messages/{platform}/conversations/{id}/messages/{message_id}/recall": {
                "post": {"summary": "撤回消息", "parameters": [
                    {"name": "platform", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "message_id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "已撤回"}, "400": {"description": "不支持或失败"}, "404": {"description": "未知平台"}}}},
            "/messages/{platform}/conversations/{id}/rename": {
                "post": {"summary": "会话改名", "parameters": [
                    {"name": "platform", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/RenameConversationRequest"}}}},
                    "responses": {"200": {"description": "已改名"}, "400": {"description": "不支持或失败"}, "404": {"description": "未知平台"}}}},
            "/messages/{platform}/conversations/{id}/dissolve": {
                "post": {"summary": "解散会话", "parameters": [
                    {"name": "platform", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "已解散"}, "400": {"description": "不支持或失败"}, "404": {"description": "未知平台"}}}},
            "/messages/{platform}/conversations/{id}/members/add": {
                "post": {"summary": "邀请成员（平台支持时）", "parameters": [
                    {"name": "platform", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/MessageAddMembersRequest"}}}},
                    "responses": {"200": {"description": "已邀请"}, "400": {"description": "不支持或失败"}, "404": {"description": "未知平台"}}}},
            "/messages/{platform}/conversations/{id}/members/remove": {
                "post": {"summary": "移除成员（平台支持时）", "parameters": [
                    {"name": "platform", "in": "path", "required": true, "schema": {"type": "string"}},
                    {"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/MessageRemoveMemberRequest"}}}},
                    "responses": {"200": {"description": "已移除"}, "400": {"description": "不支持或失败"}, "404": {"description": "未知平台"}}}},
            "/status": {
                "get": {"summary": "服务状态：是否有 worker、当前事件游标",
                    "responses": {"200": {"description": "返回 worker_active、event_cursor、store"}}}
            },
            "/timetable": {
                "get": {"summary": "缓存的教务课表（某天/连续 N 天）",
                    "parameters": [
                        {"name": "date", "in": "query", "schema": {"type": "string", "description": "YYYY-MM-DD；缺省今天"}},
                        {"name": "days", "in": "query", "schema": {"type": "integer", "default": 1, "minimum": 1, "maximum": 7}}
                    ],
                    "responses": {"200": {"description": "按天展开的课程"}, "400": {"description": "date 格式错误"}, "503": {"description": "课表快照或学期起点未同步"}}}
            },
            "/affairs/tabs": {
                "get": {"summary": "ehall 办事页签",
                    "responses": {"200": {"description": "页签与分类"}, "503": {"description": "CAS 凭证未配置"}}}
            },
            "/affairs": {
                "get": {"summary": "办事卡片（只读）", "parameters": [
                    {"name": "tab", "in": "query", "schema": {"type": "string"}},
                    {"name": "q", "in": "query", "schema": {"type": "string"}},
                    {"name": "page", "in": "query", "schema": {"type": "integer", "default": 1, "minimum": 1}},
                    {"name": "size", "in": "query", "schema": {"type": "integer", "default": 100, "minimum": 1, "maximum": 500}},
                    {"name": "limit", "in": "query", "schema": {"type": "integer", "description": "旧约定，等价 size"}}],
                    "responses": {"200": {"description": "total + items"}, "502": {"description": "ehall 拉取失败"}, "503": {"description": "CAS 凭证未配置"}}}
            },
            "/affairs/{id}/form": {
                "get": {"summary": "按需取表单 schema（字段、选项与必填）", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "表单 schema"}, "400": {"description": "卡片不是表单"}, "404": {"description": "卡片不存在"}, "502": {"description": "ehall / 学工表单拉取失败"}}}
            },
            "/affairs/{id}/attachments": {
                "post": {"summary": "上传表单附件（multipart/form-data：file + field_key）",
                    "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"multipart/form-data": {"schema": {"type": "object", "properties": {"file": {"type": "string", "format": "binary"}, "field_key": {"type": "string"}}}}}},
                    "responses": {"200": {"description": "{ok, attachment_id?, name?, size?, message?}"}, "503": {"description": "CAS 凭证未配置"}}}
            },
            "/affairs/{id}/submit": {
                "post": {"summary": "提交表单 values", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "requestBody": {"required": true, "content": {"application/json": {"schema": {"type": "object", "properties": {"values": {"type": "object"}}}}}},
                    "responses": {"200": {"description": "{ok, instance_id?, message?, errors?}"}, "502": {"description": "ehall 提交失败"}}}
            },
            "/affairs/{id}/launch": {
                "post": {"summary": "换取一次性 ST 启动 URL", "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                    "responses": {"200": {"description": "url / target / expires_at"}, "404": {"description": "卡片不存在"}, "502": {"description": "ehall 验票失败"}}}
            },
            "/knowledge/search": {
                "get": {"summary": "知识库语义检索", "parameters": [
                    {"name": "q", "in": "query", "required": true, "schema": {"type": "string"}},
                    {"name": "limit", "in": "query", "schema": {"type": "integer", "default": 10, "minimum": 1, "maximum": 100}}],
                    "responses": {"200": {"description": "命中的笔记块", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/KnowledgeHit"}}}}},
                                  "503": {"description": "知识库未配置"}}}},
            "/consumers/{name}": {
                "get": {"summary":"查看持久消费者进度、租约与失败状态",
                    "parameters":[{"name":"name","in":"path","required":true,"schema":{"type":"string"}}],
                    "responses":{"200":{"description":"消费者状态","content":{"application/json":{"schema":{"$ref":"#/components/schemas/ConsumerState"}}}},"404":{"description":"消费者不存在"}}}
            },
            "/consumers/{name}/retry": {
                "post": {"summary":"恢复重试耗尽的消费者",
                    "description":"保留当前事件与游标，重新授予尝试预算；不跳过事件。",
                    "parameters":[{"name":"name","in":"path","required":true,"schema":{"type":"string"}}],
                    "responses":{"204":{"description":"已恢复"},"409":{"description":"不存在或尚未阻塞"}}}
            },
            "/events": {
                "get": {"summary": "SSE 持久化业务事件流",
                    "description": "按提交顺序推送增量事件；SSE id 是数据库内游标，event 是 kind，data 为 DomainEvent JSON。Last-Event-ID 优先；没有游标时默认从最新开始（after=latest），只有显式 after=0 才回放全部历史。响应头 X-Event-Cursor 给出起点游标。空闲轮询按 200ms→2s 退避。无历史快照或原始 Agent 正文。迁移前事件不补录。",
                    "parameters": [
                        {"name":"after","in":"query","schema":{"type":"string","default":"latest","description":"整数游标或 latest；缺省 latest"}},
                        {"name":"Last-Event-ID","in":"header","schema":{"type":"string","pattern":"^[0-9]+$"}}
                    ],
                    "responses": {"400":{"description":"无效、负数或超前于当前数据库的游标"},"200": {"description": "text/event-stream；每个 data 对应 DomainEvent，错误事件 events_unavailable 不推进游标", "content": {"text/event-stream": {"schema": {"type": "string"}}}}}}
            },
            "/events/cursor": {
                "get": {"summary": "当前事件游标", "responses": {"200": {"description": "cursor 字段"}}}
            },
            "/openapi.json": {
                "get": {"summary": "本规范", "responses": {"200": {"description": "OpenAPI 文档"}}}
            }
        }
    });
    let schemas = spec["components"]["schemas"]
        .as_object_mut()
        .expect("schemas object");
    let mut definitions = serde_json::Map::new();
    for schema in schemas.values_mut() {
        if let Some(local) = schema.as_object_mut().and_then(|s| s.remove("definitions")) {
            definitions.extend(local.as_object().expect("definitions object").clone());
        }
    }
    for (name, schema) in definitions {
        schemas.entry(name).or_insert(schema);
    }
    for path in spec["paths"]
        .as_object_mut()
        .expect("paths object")
        .values_mut()
    {
        for operation in path.as_object_mut().expect("path item").values_mut() {
            operation["responses"]["401"] = json!({"description":"未认证","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Error"}}}});
        }
    }
    spec
}

/// 引用指向 OpenAPI components，避免嵌入 RootSchema 后留下悬空 definitions 引用。
fn component_schema<T: schemars::JsonSchema>() -> Value {
    let mut settings = schemars::r#gen::SchemaSettings::draft2019_09();
    settings.definitions_path = "#/components/schemas/".into();
    let schema = settings.into_generator().into_root_schema_for::<T>();
    let mut value = serde_json::to_value(schema).expect("schema serialization");
    value
        .as_object_mut()
        .expect("schema object")
        .remove("$schema");
    value
}
