-- 记忆类型（VPetLLM MemoryAtomType）：episodic(事件)/planned(计划)/factual(事实)/
-- relational(关系)/preference(偏好)，驱动按类型衰减与 Planned 到期。
-- 存量按 kind 回填：summary/message → episodic，fact → factual。
ALTER TABLE memories ADD COLUMN mem_type TEXT NOT NULL DEFAULT 'factual'
    CHECK (mem_type IN ('episodic','planned','factual','relational','preference'));
UPDATE memories SET mem_type = CASE
    WHEN kind IN ('summary', 'message') THEN 'episodic'
    WHEN kind = 'fact' THEN 'factual'
    ELSE 'factual' END;
PRAGMA user_version = 7;
