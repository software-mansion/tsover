/*
 * Copyright 2026 Software Mansion S.A.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package diagnostics

// Keep 19000 and 19001 reserved for the former opt-in warnings.
var TsoverGenericMethod = &Message{code: 19002, category: CategoryError, key: "Tsover_generic_method_19002", text: "Operator overloads cannot declare their own type parameters."}
var TsoverMixedDeferral = &Message{code: 19003, category: CategoryError, key: "Tsover_mixed_deferral_19003", text: "An operator overload must return either a value or Symbol.deferOperation, not a union of both."}
var TsoverInvalidPair = &Message{code: 19004, category: CategoryMessage, key: "Tsover_invalid_pair_19004", text: "Incompatible union members '{0}' and '{1}'."}

// Incremental builds store only the message key. Upstream's generated lookup
// does not know these messages.
func tsoverKeyToMessage(key Key) *Message {
	for _, message := range []*Message{TsoverGenericMethod, TsoverMixedDeferral, TsoverInvalidPair} {
		if message.key == key {
			return message
		}
	}
	return nil
}
